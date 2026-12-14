//! Public backup boundary: signed service policy is part of the same node.
use crate::common::{local_direct_resource_config, spawn_local_relay_config};
use std::{
    net::Ipv4Addr,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use miocube_native::{
    genesis_recovery::GenesisCredential,
    manual_admission::{AdmissionRequest, AdmissionStage},
    native_client::{DeviceAlias, MembershipStage, NativeClient, NativeHostCapabilities},
    native_network::NativeNetwork,
    node_backup::{NodeBackup, ReplacementPackage, ReplacementReceipt},
    service_policy::{Service, ServiceRule},
};
use miocube_types::host_ipc::{LocalApiPendingAction, LocalApiStage};
use p2panda_core::{Hash, SigningKey};

const BACKUP_PASSPHRASE: &str = "portable-capsule-test-passphrase";

fn owned_directory() -> PathBuf {
    std::env::temp_dir().join(format!(
        "miocube-device-backup-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

#[tokio::test]
async fn backup_compositions_require_qualification_on_every_open() {
    let owned = owned_directory();
    std::fs::create_dir(&owned).unwrap();
    let source = owned.join("status-source");
    let client = NativeClient::create_with_resources(
        &source,
        Ipv4Addr::LOCALHOST,
        local_direct_resource_config(),
    )
    .await
    .unwrap();
    client
        .export_recovery_card(Some("test-passphrase"))
        .await
        .unwrap();
    client.acknowledge_recovery_saved().await.unwrap();
    client
        .set_device_display_name("Travel laptop")
        .await
        .unwrap();
    let identity = client.status().await.node.node_id;
    client.close().await.unwrap();
    NativeNetwork::open(&source)
        .await
        .unwrap()
        .create_backup(owned.join("first"))
        .await
        .unwrap();
    let mut observations = Vec::new();
    let first = NativeClient::open(owned.join("first"), Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    observations.push((
        "known backup direct open",
        first.status().await.replacement_ready,
    ));
    assert_eq!(first.status().await.node.node_id, identity);
    first.close().await.unwrap();
    let restored = NativeNetwork::restore_backup(owned.join("first"), owned.join("restored"))
        .await
        .unwrap();
    restored.create_backup(owned.join("second")).await.unwrap();
    let second = NativeClient::open(owned.join("second"), Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    observations.push((
        "restored then backed up",
        second.status().await.replacement_ready,
    ));
    second.close().await.unwrap();
    let original = NativeClient::open(&source, Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    assert!(original.status().await.replacement_ready);
    original
        .prepare_node_replacement(owned.join("portable"), BACKUP_PASSPHRASE)
        .await
        .unwrap();
    let text = std::fs::read_to_string(owned.join("portable")).unwrap();
    let target = owned.join("portable-target");
    for passphrase in ["", "wrong-test-passphrase"] {
        assert!(
            NativeClient::restore_node_replacement(&text, &target, Ipv4Addr::LOCALHOST, passphrase)
                .await
                .is_err()
        );
        assert!(
            !target.exists(),
            "failed decryption must not initialize the target"
        );
    }
    let portable = NativeClient::restore_node_replacement(
        &text,
        &target,
        Ipv4Addr::LOCALHOST,
        BACKUP_PASSPHRASE,
    )
    .await
    .unwrap();
    let portable_status = portable.status().await;
    assert!(portable_status.has_device_alias);
    assert_eq!(
        portable_status.display_name.as_deref(),
        Some("Travel laptop")
    );
    observations.push(("portable import", portable_status.replacement_ready));
    portable.close().await.unwrap();
    NativeNetwork::open(owned.join("portable-target"))
        .await
        .unwrap()
        .create_backup(owned.join("portable-legacy"))
        .await
        .unwrap();
    let composed = NativeClient::open(owned.join("portable-legacy"), Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let composed_status = composed.status().await;
    assert!(composed_status.has_device_alias);
    assert_eq!(
        composed_status.display_name.as_deref(),
        Some("Travel laptop")
    );
    observations.push((
        "portable then legacy backup",
        composed_status.replacement_ready,
    ));
    composed.close().await.unwrap();
    std::fs::remove_dir_all(&owned).unwrap();
    for (composition, ready) in observations {
        assert!(
            !ready,
            "{composition} discarded the qualification requirement"
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn explicit_machine_name_survives_initial_creation_join_and_replacement_until_uds_reset() {
    use miocube_native::{
        local_api::connect_and_call,
        unix_local_api::{
            CancellationToken, UnixDaemonConfig, connect_unix_socket, run_unix_daemon,
        },
    };
    use miocube_types::host_ipc::{
        ConfigEdit, LocalApiRequest as Request, LocalApiResponse as Response,
    };
    use std::{path::Path, time::Duration};

    async fn restore_named(
        client: NativeClient,
        contact: iroh::EndpointAddr,
        root: &Path,
        machine: &str,
    ) -> PathBuf {
        let status = client.status().await;
        assert!(status.has_device_alias);
        assert_eq!(status.display_name.as_deref(), Some(machine));
        let identity = status.node.node_id;
        let archive = root.join("copy");
        client
            .prepare_node_replacement(&archive, BACKUP_PASSPHRASE)
            .await
            .unwrap();
        let target = root.join("restored");
        let restored = NativeClient::restore_node_replacement_from(
            &archive,
            &target,
            Ipv4Addr::LOCALHOST,
            BACKUP_PASSPHRASE,
        )
        .await
        .unwrap();
        let status = restored.status().await;
        assert!(status.has_device_alias);
        assert_eq!(status.display_name.as_deref(), Some(machine));
        assert_eq!(status.node.node_id, identity);
        // Use the ordinary qualification gate, not a bypass for opening settings.
        restored.complete_node_replacement(contact).await.unwrap();
        assert!(restored.status().await.replacement_ready);
        restored.close().await.unwrap();
        target
    }

    async fn check_uds_reset(path: PathBuf, machine: &str) {
        let config = UnixDaemonConfig {
            socket_path: path.parent().unwrap().join("run/api.sock"),
            data_dir: path.clone(),
            operator_uid: None,
        };
        let shutdown = CancellationToken::new();
        let mut daemon = tokio::spawn(run_unix_daemon(config.clone(), shutdown.clone()));
        let mut stream = tokio::select! {
            result = &mut daemon => panic!("daemon exited during startup: {result:?}"),
            stream = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Ok(stream) = connect_unix_socket(&config.socket_path).await {
                        break stream;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }) => stream.expect("daemon did not bind"),
        };
        let Response::Status { snapshot } = connect_and_call(&mut stream, Request::Status)
            .await
            .unwrap()
        else {
            panic!("expected LocalAPI status");
        };
        assert_eq!(snapshot.stage, LocalApiStage::Running);
        assert!(snapshot.has_device_alias);
        assert_eq!(snapshot.display_name.as_deref(), Some(machine));
        assert!(matches!(
            connect_and_call(
                &mut stream,
                Request::SetConfig(ConfigEdit::UseSystemName {})
            )
            .await
            .unwrap(),
            Response::Ok
        ));
        let Response::Status { snapshot } = connect_and_call(&mut stream, Request::Status)
            .await
            .unwrap()
        else {
            panic!("expected LocalAPI status after choosing the system name");
        };
        assert!(!snapshot.has_device_alias);
        assert_eq!(snapshot.display_name.as_deref(), Some(machine));
        drop(stream);
        shutdown.cancel();
        daemon.await.unwrap().unwrap();
        let reopened = NativeClient::open(path, Ipv4Addr::LOCALHOST).await.unwrap();
        let status = reopened.status().await;
        assert!(!status.has_device_alias);
        assert_eq!(status.display_name.as_deref(), Some(machine));
        reopened.close().await.unwrap();
    }

    let root = tempfile::tempdir().unwrap();
    let (relay, _, resources) = spawn_local_relay_config(false).await;
    let guest = NativeClient::create_with_resources(
        root.path().join("default-name"),
        Ipv4Addr::LOCALHOST,
        resources.clone(),
    )
    .await
    .unwrap();
    let default = guest.status().await;
    assert!(!default.has_device_alias);
    let machine = default
        .display_name
        .expect("test system must have a valid machine name");
    guest.close().await.unwrap();
    let alias = DeviceAlias::new(&machine).unwrap();
    let host = NativeHostCapabilities::default();
    let owner = host
        .clone()
        .create(
            root.path().join("owner"),
            Ipv4Addr::LOCALHOST,
            resources.clone(),
            Some(&alias),
        )
        .await
        .unwrap();
    owner
        .export_recovery_card(Some(BACKUP_PASSPHRASE))
        .await
        .unwrap();
    owner.acknowledge_recovery_saved().await.unwrap();
    let invitation = owner.invitation().await.unwrap();
    let joined = host
        .join(
            root.path().join("member"),
            &invitation,
            Ipv4Addr::LOCALHOST,
            resources,
            Some(&alias),
        )
        .await
        .unwrap();
    assert_eq!(
        joined.request_admission(&invitation).await.unwrap(),
        AdmissionStage::AwaitingApproval
    );
    let request = owner.requests().await.unwrap().pop().unwrap();
    owner.approve(&request).await.unwrap();
    assert_eq!(
        joined.request_admission(&invitation).await.unwrap(),
        AdmissionStage::Complete
    );
    let member_contact = joined.address();
    let owner_contact = owner.address();
    let created_copy_dir = root.path().join("creation");
    let joined_copy_dir = root.path().join("join");
    std::fs::create_dir(&created_copy_dir).unwrap();
    std::fs::create_dir(&joined_copy_dir).unwrap();
    // Keep the qualified member live while replacing the owner. The restored
    // owner then acts as the member's contact for its own replacement.
    let created = restore_named(owner, member_contact, &created_copy_dir, &machine).await;
    let restored_owner = NativeClient::open(&created, Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    assert_eq!(restored_owner.address().id, owner_contact.id);
    let joined = restore_named(joined, restored_owner.address(), &joined_copy_dir, &machine).await;
    restored_owner.close().await.unwrap();
    check_uds_reset(created, &machine).await;
    check_uds_reset(joined, &machine).await;
    relay.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_backup_activation_does_not_trust_inherited_precode_counts() {
    let owned = owned_directory();
    std::fs::create_dir(&owned).unwrap();
    let source_path = owned.join("counter-source");
    let mut source = NativeNetwork::create(&source_path).await.unwrap();
    let expiry = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let code = source.issue_precode(expiry, Some(1)).await.unwrap();
    let initial = source.precode_usage_status(&code).await.unwrap();
    assert_eq!(initial.saved_uses, Some(0));
    assert!(initial.count_trusted);
    source
        .create_backup(owned.join("counter-copy"))
        .await
        .unwrap();
    let copy = NativeNetwork::open(owned.join("counter-copy"))
        .await
        .unwrap();
    let mut observations = vec![(
        "new snapshot direct open",
        copy.precode_usage_status(&code)
            .await
            .unwrap()
            .count_trusted,
    )];
    copy.close().await;
    let original = NativeNetwork::open(&source_path).await.unwrap();
    let original_trusted = original
        .precode_usage_status(&code)
        .await
        .unwrap()
        .count_trusted;
    original.close().await;
    let restored =
        NativeNetwork::restore_backup(owned.join("counter-copy"), owned.join("counter-restored"))
            .await
            .unwrap();
    observations.push((
        "explicit restore",
        restored
            .precode_usage_status(&code)
            .await
            .unwrap()
            .count_trusted,
    ));
    restored
        .create_backup(owned.join("counter-rebacked"))
        .await
        .unwrap();
    let rebacked = NativeNetwork::open(owned.join("counter-rebacked"))
        .await
        .unwrap();
    observations.push((
        "unqualified restore rebacked",
        rebacked
            .precode_usage_status(&code)
            .await
            .unwrap()
            .count_trusted,
    ));
    rebacked.close().await;
    // Optional compatibility fixtures are produced through the public backup
    // API of immutable older SDKs. Only their local count status is read; no
    // old invitation is ever submitted for redemption or sent over a network.
    if let Some(root) = std::env::var_os("MIOCUBE_LEGACY_BACKUP_FIXTURES") {
        for label in ["native5", "native6"] {
            let fixture = PathBuf::from(&root).join(label);
            let bytes: [u8; 128] = std::fs::read(fixture.join("code.private"))
                .unwrap()
                .try_into()
                .unwrap();
            let code = miocube_native::precode::Precode::decode(&bytes).unwrap();
            let node = NativeNetwork::open(fixture.join("backup")).await.unwrap();
            observations.push((
                label,
                node.precode_usage_status(&code)
                    .await
                    .unwrap()
                    .count_trusted,
            ));
            node.close().await;
        }
    }
    std::fs::remove_dir_all(&owned).unwrap();
    assert!(
        original_trusted,
        "creating a copy must not stop the active source's codes"
    );
    for (entry, trusted) in observations {
        assert!(!trusted, "{entry} trusted an inherited precode count");
    }
}

async fn pending_applicant(
    owner: &NativeClient,
    path: PathBuf,
    resources: miocube_native::resources::ResourceConfig,
) -> AdmissionRequest {
    let invitation = owner.invitation().await.unwrap();
    let applicant =
        NativeClient::join_with_resources(path, &invitation, Ipv4Addr::LOCALHOST, resources)
            .await
            .unwrap();
    assert_eq!(
        applicant.request_admission(&invitation).await.unwrap(),
        AdmissionStage::AwaitingApproval
    );
    let request = owner.requests().await.unwrap().pop().unwrap();
    assert_eq!(request.applicant, applicant.status().await.node.node_id);
    applicant.close().await.unwrap();
    request
}

async fn assert_sdk_snapshot(
    client: &NativeClient,
    stage: MembershipStage,
    request: &AdmissionRequest,
) {
    use miocube_native::client_commands::{Command, dispatch};
    let snapshot = client.state_snapshot().await.unwrap();
    assert_eq!(snapshot.stage, stage);
    assert!(snapshot.status.recovery_saved);
    assert!(snapshot.admission_history.iter().any(
        |entry| entry.applicant == request.applicant && entry.request_id == request.request_id
    ));
    let expected = if stage == MembershipStage::Ready {
        std::slice::from_ref(request)
    } else {
        &[]
    };
    assert_eq!(snapshot.pending_admissions, expected);
    assert_eq!(client.requests().await.unwrap(), expected);
    let wire = Box::pin(dispatch(client, Command::StateSnapshot))
        .await
        .unwrap();
    let status = Box::pin(dispatch(client, Command::Status)).await.unwrap();
    assert_eq!(wire["status"], status);
    let label = match stage {
        MembershipStage::RestoringAuthorization => "RestoringAuthorization",
        MembershipStage::Ready => "Complete",
        MembershipStage::Removed => "Removed",
        _ => panic!("unexpected replacement stage: {stage:?}"),
    };
    assert_eq!(status["stage"], label);
    assert_eq!(
        wire["pending_admissions"].as_array().unwrap().len(),
        expected.len()
    );
}

async fn assert_local_api(
    client: NativeClient,
    path: PathBuf,
    stage: LocalApiStage,
    request: &AdmissionRequest,
) {
    use miocube_native::{
        local_api::{LocalApiConnectionContext, LocalApiServer},
        local_frame::LeaseRegistry,
    };
    use miocube_types::host_ipc::{
        LocalApiAccessTier, LocalApiHostMode, LocalApiRequest as Request,
        LocalApiResponse as Response,
    };

    let server = LocalApiServer::with_client(
        std::sync::Arc::new(client),
        path,
        LocalApiHostMode::Standalone,
        None,
        LeaseRegistry::new(),
    );
    let context = LocalApiConnectionContext {
        tier: LocalApiAccessTier::Admin,
        caller_id: "owner".into(),
        transport_label: "replacement-test".into(),
    };
    let Response::Status { snapshot } = server.handle_request(&context, Request::Status).await
    else {
        panic!("missing replacement status")
    };
    assert_eq!(snapshot.stage, stage);
    if stage == LocalApiStage::Removed {
        assert_eq!(
            snapshot.pending_actions,
            [LocalApiPendingAction::ReapplyAfterRemoval]
        );
    } else {
        assert!(snapshot.pending_actions.is_empty());
    }
    let Response::Requests { requests } =
        server.handle_request(&context, Request::ListRequests).await
    else {
        panic!("missing pending requests")
    };
    if stage == LocalApiStage::Running {
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].applicant, request.applicant.to_string());
        assert_eq!(requests[0].id, hex::encode(request.request_id));
    } else {
        assert!(snapshot.active_services.is_empty());
        assert!(requests.is_empty());
    }
    server.shutdown().await;
}

#[tokio::test]
async fn qualified_legacy_copy_keeps_fresh_precode_counts_across_reopen() {
    let owned = owned_directory();
    std::fs::create_dir(&owned).unwrap();
    // The precode issued before reopening needs a route that survives rebinding.
    let (relay, relay_url, resources) = spawn_local_relay_config(false).await;
    let source_path = owned.join("qualified-source");
    let source =
        NativeClient::create_with_resources(&source_path, Ipv4Addr::LOCALHOST, resources.clone())
            .await
            .unwrap();
    source
        .export_recovery_card(Some("test-passphrase"))
        .await
        .unwrap();
    source.acknowledge_recovery_saved().await.unwrap();
    let expiry = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let peer_invitation = source.issue_precode(expiry, Some(1)).await.unwrap();
    let peer = NativeClient::join_with_resources(
        owned.join("current-peer"),
        &peer_invitation,
        Ipv4Addr::LOCALHOST,
        resources.clone(),
    )
    .await
    .unwrap();
    assert!(matches!(
        peer.request_admission(&peer_invitation).await.unwrap(),
        miocube_native::manual_admission::AdmissionStage::Complete
    ));
    let request = pending_applicant(&source, owned.join("pending"), resources.clone()).await;
    let inherited = source.issue_precode(expiry, Some(1)).await.unwrap();
    assert_eq!(source.precode_uses(&inherited).await.unwrap(), 0);
    source.close().await.unwrap();
    NativeNetwork::open(&source_path)
        .await
        .unwrap()
        .create_backup(owned.join("qualified-copy"))
        .await
        .unwrap();
    let copy = NativeClient::open(owned.join("qualified-copy"), Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    assert!(!copy.status().await.replacement_ready);
    assert_sdk_snapshot(&copy, MembershipStage::RestoringAuthorization, &request).await;
    assert!(copy.approve(&request).await.is_err());
    assert!(copy.precode_uses(&inherited).await.is_err());
    let contact = peer.address().with_relay_url(relay_url.parse().unwrap());
    assert!(
        copy.complete_node_replacement(contact).await.unwrap()["ready"]
            .as_bool()
            .unwrap()
    );
    assert!(copy.precode_uses(&inherited).await.is_err());
    assert_sdk_snapshot(&copy, MembershipStage::Ready, &request).await;
    let fresh = copy.issue_precode(expiry, Some(1)).await.unwrap();
    assert_eq!(copy.precode_uses(&fresh).await.unwrap(), 0);
    assert_local_api(
        copy,
        owned.join("qualified-copy"),
        LocalApiStage::Running,
        &request,
    )
    .await;
    let copy = NativeClient::open(owned.join("qualified-copy"), Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    assert!(copy.status().await.replacement_ready);
    assert_eq!(copy.precode_uses(&fresh).await.unwrap(), 0);
    let joined = NativeClient::join_with_resources(
        owned.join("fresh-member"),
        &fresh,
        Ipv4Addr::LOCALHOST,
        resources,
    )
    .await
    .unwrap();
    assert!(matches!(
        joined.request_admission(&fresh).await.unwrap(),
        miocube_native::manual_admission::AdmissionStage::Complete
    ));
    assert_eq!(copy.precode_uses(&fresh).await.unwrap(), 1);
    assert!(copy.precode_uses(&inherited).await.is_err());
    joined.close().await.unwrap();
    copy.close().await.unwrap();
    peer.close().await.unwrap();
    relay.shutdown().await.unwrap();
    std::fs::remove_dir_all(&owned).unwrap();
}

#[tokio::test]
async fn complete_node_backup_retains_effective_service_policy() {
    let owned = owned_directory();
    std::fs::create_dir(&owned).unwrap();
    let source = owned.join("source");
    let client = NativeClient::create_with_resources(
        &source,
        Ipv4Addr::LOCALHOST,
        local_direct_resource_config(),
    )
    .await
    .unwrap();
    assert!(client.export_recovery_card(None).await.is_err());
    assert!(!client.status().await.recovery_saved);
    assert!(client.acknowledge_recovery_saved().await.is_err());
    let card = client
        .export_recovery_card(Some("test-passphrase"))
        .await
        .unwrap();
    assert!(!card.is_empty());
    client.acknowledge_recovery_saved().await.unwrap();
    let identity = client.status().await.node.node_id;
    let request = pending_applicant(
        &client,
        owned.join("pending"),
        local_direct_resource_config(),
    )
    .await;
    let rule = ServiceRule {
        members: false,
        guests: false,
        allowed: Default::default(),
        denied: Default::default(),
    };
    let revision = client
        .set_service_rule(identity, Service::Files, None, rule.clone())
        .await
        .unwrap();
    client.close().await.unwrap();
    let node = NativeNetwork::open(&source).await.unwrap();
    node.create_backup(owned.join("backup")).await.unwrap();
    let restored = NativeNetwork::restore_backup(owned.join("backup"), owned.join("restored"))
        .await
        .unwrap();
    assert_eq!(restored.status().node_id, identity);
    restored.close().await;
    let restored = NativeClient::open(owned.join("restored"), Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    assert!(!restored.status().await.replacement_ready);
    let premature = owned.join("premature-receiver");
    assert!(restored.enable_files(&premature).await.is_err());
    assert!(!premature.exists());
    let status = restored.service_status().await.unwrap();
    let actual = status["policies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["provider"] == identity.to_string())
        .cloned();
    let recovery_saved = restored.status().await.recovery_saved;
    assert_sdk_snapshot(&restored, MembershipStage::RestoringAuthorization, &request).await;
    // No current peer exists here, so the real LocalAPI worker cannot race the read.
    assert_local_api(
        restored,
        owned.join("restored"),
        LocalApiStage::RestoringAuthorization,
        &request,
    )
    .await;

    // A new backup of a departed administrator has no receipt either.
    let original = NativeClient::open(&source, Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let leave = original
        .propose_device_operation(miocube_types::device::DeviceAction::Leave, identity)
        .await
        .unwrap();
    original
        .confirm_device_operation(serde_json::from_value(leave["operation"]["id"].clone()).unwrap())
        .await
        .unwrap();
    original.close().await.unwrap();
    let path = owned.join("removed");
    NativeNetwork::open(&source)
        .await
        .unwrap()
        .create_backup(&path)
        .await
        .unwrap();
    let removed = NativeClient::open(&path, Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    assert!(!removed.status().await.replacement_ready);
    assert_sdk_snapshot(&removed, MembershipStage::Removed, &request).await;
    assert_local_api(removed, path, LocalApiStage::Removed, &request).await;
    std::fs::remove_dir_all(owned).unwrap();
    let policy = actual.expect("complete node backup dropped the effective service policy");
    assert_eq!(policy["revision"], revision.to_string());
    assert_eq!(policy["rule"], serde_json::to_value(rule).unwrap());
    assert!(
        recovery_saved,
        "complete node backup dropped the original recovery-save confirmation"
    );
}

#[tokio::test]
async fn failed_capsule_save_retains_paused_source_until_explicit_abort() {
    let owned = owned_directory();
    std::fs::create_dir(&owned).unwrap();
    let source = owned.join("source");
    let client = NativeClient::create_with_resources(
        &source,
        Ipv4Addr::LOCALHOST,
        local_direct_resource_config(),
    )
    .await
    .unwrap();
    client
        .export_recovery_card(Some("test-passphrase"))
        .await
        .unwrap();
    client.acknowledge_recovery_saved().await.unwrap();
    let identity = client.status().await.node.node_id;
    // A missing parent is a real filesystem failure, without fault hooks.
    assert!(
        client
            .prepare_node_replacement(owned.join("absent/capsule"), BACKUP_PASSPHRASE)
            .await
            .is_err()
    );
    assert!(source.join("node.key").exists());
    assert!(source.join("genesis.credential").exists());
    assert!(
        NativeClient::open(&source, Ipv4Addr::LOCALHOST)
            .await
            .is_err()
    );
    let path = owned.join("retry-capsule");
    NativeClient::retry_node_replacement_backup(&source, &path, BACKUP_PASSPHRASE)
        .await
        .unwrap();
    let backup =
        NodeBackup::import_encrypted(&std::fs::read_to_string(&path).unwrap(), BACKUP_PASSPHRASE)
            .unwrap();
    assert_eq!(backup.package.identity, identity);
    let wrong_package = ReplacementPackage::new(identity, backup.package.network);
    let wrong = ReplacementReceipt::sign(
        wrong_package,
        [9; 16],
        vec![backup.package.network.genesis],
        &SigningKey::from_bytes(&backup.node.key),
    )
    .unwrap();
    assert!(NativeClient::finalize_node_replacement(&source, &wrong).is_err());
    assert!(source.join("node.key").exists());
    assert!(source.join("genesis.credential").exists());
    assert!(NativeClient::abort_node_replacement(&source, backup.package.id, false).is_err());
    assert!(
        NativeClient::abort_node_replacement(&source, Hash::digest(b"wrong operation"), true)
            .is_err()
    );
    assert!(
        NativeClient::open(&source, Ipv4Addr::LOCALHOST)
            .await
            .is_err()
    );
    NativeClient::abort_node_replacement(&source, backup.package.id, true).unwrap();
    let reopened = NativeClient::open(&source, Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    assert_eq!(reopened.status().await.node.node_id, identity);
    assert!(
        reopened.credential_custody().await.unwrap()["holds_genesis"]
            .as_bool()
            .unwrap()
    );
    reopened.close().await.unwrap();
    std::fs::remove_dir_all(owned).unwrap();
}

#[tokio::test]
async fn portable_backup_preserves_completed_rotation_and_refuses_pending_rotation() {
    let owned = owned_directory();
    std::fs::create_dir(&owned).unwrap();
    let source = owned.join("source");
    let mut node = NativeNetwork::create(&source).await.unwrap();
    node.save_resource_configuration(&local_direct_resource_config())
        .unwrap();
    let saved = std::fs::read(source.join("genesis.credential")).unwrap();
    let credential = GenesisCredential::from_saved(
        saved[..32].try_into().unwrap(),
        Hash::from_bytes(saved[32..].try_into().unwrap()),
    );
    let mut session = node.begin_management_session();
    let rotation = node
        .begin_admission_rotation(&mut session, credential)
        .await
        .unwrap();
    node.close().await;
    let client = NativeClient::open(&source, Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    client
        .export_recovery_card(Some("test-passphrase"))
        .await
        .unwrap();
    client.acknowledge_recovery_saved().await.unwrap();
    assert!(
        client
            .prepare_node_replacement(owned.join("pending-capsule"), BACKUP_PASSPHRASE)
            .await
            .is_err()
    );
    assert!(!source.join("replacement.source").exists());
    let mut node = NativeNetwork::open(&source).await.unwrap();
    let saved = std::fs::read(source.join("genesis.credential")).unwrap();
    let credential = GenesisCredential::from_saved(
        saved[..32].try_into().unwrap(),
        Hash::from_bytes(saved[32..].try_into().unwrap()),
    );
    let mut session = node.begin_management_session();
    let resumed = node
        .resume_admission_rotation(&mut session, credential, rotation.id)
        .await
        .unwrap();
    assert_eq!(resumed.id, rotation.id);
    node.finish_admission_rotation(&mut session).await.unwrap();
    node.close().await;
    let client = NativeClient::open(&source, Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let path = owned.join("complete-capsule");
    client
        .prepare_node_replacement(&path, BACKUP_PASSPHRASE)
        .await
        .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    let backup = NodeBackup::import_encrypted(&text, BACKUP_PASSPHRASE).unwrap();
    assert_eq!(backup.node.native_rotation.rotations.len(), 1);
    assert_eq!(backup.node.native_rotation.acknowledgements.len(), 1);
    assert!(!backup.node.native_rotation.materials.is_empty());
    assert_eq!(backup.node.generation, rotation.generation);
    let target = owned.join("target");
    let restored = NativeClient::restore_node_replacement_from(
        &path,
        &target,
        Ipv4Addr::LOCALHOST,
        BACKUP_PASSPHRASE,
    )
    .await
    .unwrap();
    assert!(!restored.status().await.replacement_ready);
    restored.close().await.unwrap();
    let restored = NativeNetwork::open(&target).await.unwrap();
    let progress = restored.rotation_progress().await.unwrap().unwrap();
    assert_eq!(progress.id, rotation.id);
    assert_eq!(
        progress.stage,
        miocube_native::admission_rotation::RotationStage::Complete
    );
    assert_eq!(progress.acknowledged.len(), 1);
    restored.close().await;
    std::fs::remove_dir_all(owned).unwrap();
}

mod admission_retention {
    use super::*;
    use iroh::endpoint::{ControlConnection, ControlMessageFormat, RestrictedEndpoint};
    use miocube_core::{admission_request_wire, connection_coordinator::ADMISSION_RECEIPT_ALPN};
    use miocube_native::{
        admission_gate::{ADMISSION_REQUEST_ALPN, ProtocolScope},
        admission_progress::{AdmissionReceipt, RECEIPT_DONE, RECEIPT_PROVE, RECEIPT_STOP},
        admission_proof::{AdmissionScope, AdmissionSecret, prove_client},
        control_protocol::AuthenticatedControl,
        daily_management::ManagementAction,
        manual_admission::{AdmissionRequest, AdmissionStage, ManualExchange, ManualInvitation},
        node_control_backup::{ADMISSION_RETENTION, AdmissionLedger, CompletionReceipt},
    };
    use std::sync::Arc;

    async fn pair(
        client: &RestrictedEndpoint,
        server: &RestrictedEndpoint,
    ) -> (Arc<ControlConnection>, Arc<ControlConnection>) {
        let target = iroh::EndpointAddr::new(server.id()).with_addrs(server.addr().addrs);
        let (outgoing, incoming) = tokio::join!(
            client.connect_control(target, ADMISSION_REQUEST_ALPN),
            async {
                server
                    .accept()
                    .await
                    .unwrap()
                    .accept_control()
                    .unwrap()
                    .await
            },
        );
        (Arc::new(outgoing.unwrap()), Arc::new(incoming.unwrap()))
    }

    async fn applicant(path: &std::path::Path, invitation: ManualInvitation) -> NativeNetwork {
        let node = NativeNetwork::join(path, invitation).await.unwrap();
        node.save_resource_configuration(&local_direct_resource_config())
            .unwrap();
        node
    }

    async fn receipt_endpoint(node: &NativeNetwork) -> RestrictedEndpoint {
        node.admission_gate()
            .register_protocol(ADMISSION_RECEIPT_ALPN, ProtocolScope::AdmissionRequest);
        node.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap()
    }

    // Unknown triples are closed before AUTH. A withdrawn grant gets STOP;
    // a retained result must still complete the current secret proof.
    async fn retry(
        client: &RestrictedEndpoint,
        provider: &NativeClient,
        receipt: AdmissionReceipt,
        scope: &AdmissionScope,
        secret: &AdmissionSecret,
    ) -> Option<[u8; 4]> {
        let connection = Arc::new(
            client
                .connect_control(provider.address(), ADMISSION_RECEIPT_ALPN)
                .await
                .unwrap(),
        );
        let exchange = connection.open_control_exchange().await.unwrap();
        let wire = receipt.encode();
        exchange
            .send_message(ControlMessageFormat::Fixed { length: wire.len() }, &wire)
            .await
            .unwrap();
        exchange.finish_send().await.unwrap();
        let response = exchange
            .recv_message(ControlMessageFormat::Fixed { length: 4 })
            .await
            .ok()?;
        let result = if response.as_slice() == RECEIPT_STOP {
            response
        } else {
            assert_eq!(
                response.as_slice(),
                RECEIPT_PROVE,
                "DONE requires a live proof"
            );
            let _proof = prove_client(&connection, scope, secret).await.ok()?;
            exchange
                .recv_message(ControlMessageFormat::EndTerminated { maximum: 4 })
                .await
                .unwrap()
        };
        connection.close(0u32.into(), b"receipt checked");
        Some(result.try_into().unwrap())
    }

    #[tokio::test]
    async fn manual_completion_survives_lost_done_delivery_eviction_and_encrypted_replacement() {
        let work = tempfile::tempdir().unwrap();
        let source = work.path().join("source");
        let target = work.path().join("target");
        let member = work.path().join("member");
        let backup = work.path().join("portable");
        let ip = Ipv4Addr::LOCALHOST;
        let creator =
            NativeClient::create_with_resources(&source, ip, local_direct_resource_config())
                .await
                .unwrap();
        creator
            .export_recovery_card(Some("test-passphrase"))
            .await
            .unwrap();
        creator.acknowledge_recovery_saved().await.unwrap();
        creator.close().await.unwrap();

        let mut admin = NativeNetwork::open(&source).await.unwrap();
        let invitation = admin.manual_invitation().unwrap();
        let mut joining = applicant(&member, invitation).await;
        let provider = admin.bind_endpoint(ip).await.unwrap();
        let peer = receipt_endpoint(&joining).await;
        let (client, server) = pair(&peer, &provider).await;
        let (request, served) = tokio::join!(
            joining.request_manual_admission(&client),
            admin.serve_manual_admission(&server)
        );
        assert!(matches!(request.unwrap(), ManualExchange::AwaitingApproval));
        served.unwrap();
        let request = admin.manual_requests().await.unwrap().pop().unwrap();
        let approved = admin.approve_manual_admission(&request).await.unwrap();

        // On this single-thread runtime drop the receiving future as soon as
        // DeliveryComplete commits and the provider sends DONE, before the
        // applicant can consume it. Read back the actual durable retry below.
        tokio::select! {
            biased;
            served = admin.serve_manual_admission(&server) => assert_eq!(served.unwrap(), AdmissionStage::Complete),
            _ = async {
                let ManualExchange::Materials(delivery) = joining.request_manual_admission(&client).await.unwrap()
                    else { panic!("missing approved delivery") };
                joining.complete_manual_admission(delivery).await.unwrap();
            } => panic!("applicant consumed DONE"),
        }
        client.close(0u32.into(), b"drop DONE");
        let db = sqlx::SqlitePool::connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(member.join("management.sqlite"))
                .read_only(true),
        )
        .await
        .unwrap();
        let pending: Vec<u8> = sqlx::query_scalar("SELECT receipt FROM pending_admission_receipts")
            .fetch_one(&db)
            .await
            .unwrap();
        db.close().await;
        let receipt = AdmissionReceipt::decode(pending.try_into().unwrap());
        assert_eq!(receipt.authorization, approved.authorization);
        assert_eq!(receipt.request_id, request.request_id);
        let material = std::fs::read(member.join("admission.material")).unwrap();
        let scope = AdmissionScope::new(
            *invitation.anchor.root.as_bytes(),
            u64::from_be_bytes(material[..8].try_into().unwrap()),
        );
        let secret = AdmissionSecret::from_saved(material[8..].try_into().unwrap());
        let applied = admin.status().applied_count;

        // Distinct authenticated requests on one transport. Descending IDs
        // make a mistaken sort by request ID on export observable.
        assert_eq!(ADMISSION_RETENTION, 1024);
        let (client, server) = pair(&peer, &provider).await;
        for id in (1..=ADMISSION_RETENTION).rev() {
            let attempt = AdmissionRequest {
                applicant: request.applicant,
                request_id: (id as u128).to_be_bytes(),
            };
            let mut binding = [0; 112];
            binding[..96].copy_from_slice(&invitation.encode());
            binding[96..].copy_from_slice(&attempt.request_id);
            let send = async {
                let exchange = client.open_control_exchange().await.unwrap();
                admission_request_wire::write(&exchange, &binding, attempt.applicant, None, None)
                    .await
                    .unwrap();
                exchange.finish_send().await.unwrap();
                assert_eq!(
                    exchange
                        .recv_message(ControlMessageFormat::Fixed { length: 1 })
                        .await
                        .unwrap()
                        .as_slice(),
                    &[0]
                );
            };
            let ((), served) = tokio::join!(send, admin.serve_manual_admission(&server));
            served.unwrap();
            admin.reject_manual_admission(&attempt).await.unwrap();
        }
        client.close(0u32.into(), b"pressure complete");
        provider.close().await;
        let retained = admin.manual_requests().await.unwrap();
        assert_eq!(retained.len(), ADMISSION_RETENTION);
        assert!(!retained.contains(&request));
        assert!(admin.approved_admission(&request).await.unwrap().is_none());
        admin.close().await;
        let original = NativeClient::open(&source, ip).await.unwrap();
        assert_eq!(
            retry(&peer, &original, receipt, &scope, &secret).await,
            Some(*RECEIPT_DONE)
        );
        assert_eq!(original.status().await.node.applied_count, applied);
        original
            .prepare_node_replacement(&backup, BACKUP_PASSPHRASE)
            .await
            .unwrap();
        peer.close().await;
        joining.close().await;

        let text = std::fs::read_to_string(&backup).unwrap();
        let mut decoded = NodeBackup::import_encrypted(&text, BACKUP_PASSPHRASE).unwrap();
        // Browser imports the same JSON ledger and stops inherited codes.
        let mut ledger: AdmissionLedger =
            serde_json::from_slice(&serde_json::to_vec(&decoded.node.admission).unwrap()).unwrap();
        ledger.stop_restored_codes();
        ledger.verify_shape().unwrap();
        assert!(ledger.codes.is_empty());
        assert!(
            ledger
                .approvals
                .iter()
                .all(|entry| entry.rejected && entry.authorization.is_none())
        );
        assert!(
            ledger
                .approvals
                .iter()
                .map(|a| a.request)
                .eq(retained.iter().map(|a| a.request_id))
        );
        assert!(
            ledger.completion_receipts
                == [CompletionReceipt {
                    applicant: request.applicant,
                    request: request.request_id,
                    authorization: receipt.authorization,
                }]
        );
        decoded.node.admission.completion_receipts[0].authorization = receipt.genesis;
        assert!(decoded.verify().is_err());
        drop(decoded);

        let replacement =
            NativeClient::restore_node_replacement(&text, &target, ip, BACKUP_PASSPHRASE)
                .await
                .unwrap();
        let witness = NativeClient::open(&member, ip).await.unwrap();
        assert_eq!(
            replacement
                .complete_node_replacement(witness.address())
                .await
                .unwrap()["ready"],
            true
        );
        witness.close().await.unwrap();
        let joining = NativeNetwork::open(&member).await.unwrap();
        let peer = receipt_endpoint(&joining).await;
        let other = applicant(&work.path().join("other"), invitation).await;
        let stranger = receipt_endpoint(&other).await;
        assert_eq!(
            retry(&stranger, &replacement, receipt, &scope, &secret).await,
            None
        );
        stranger.close().await;
        other.close().await;
        let mut wrong = receipt;
        wrong.request_id[0] ^= 1;
        assert_eq!(
            retry(&peer, &replacement, wrong, &scope, &secret).await,
            None
        );
        wrong = receipt;
        wrong.authorization = receipt.genesis;
        assert_eq!(
            retry(&peer, &replacement, wrong, &scope, &secret).await,
            None
        );
        assert_eq!(
            retry(
                &peer,
                &replacement,
                receipt,
                &scope,
                &AdmissionSecret::generate()
            )
            .await,
            None
        );
        assert_eq!(
            retry(&peer, &replacement, receipt, &scope, &secret).await,
            Some(*RECEIPT_DONE)
        );
        replacement.close().await.unwrap();
        let reopened = NativeClient::open(&target, ip).await.unwrap();
        assert_eq!(
            retry(&peer, &reopened, receipt, &scope, &secret).await,
            Some(*RECEIPT_DONE)
        );
        assert_eq!(reopened.status().await.node.applied_count, applied);
        reopened.close().await.unwrap();

        let mut admin = NativeNetwork::open(&target).await.unwrap();
        assert_eq!(admin.manual_requests().await.unwrap(), retained);
        assert!(admin.approved_admission(&request).await.unwrap().is_none());
        let mut session = admin.begin_management_session();
        admin
            .manage(
                &mut session,
                ManagementAction::RemoveMember(request.applicant),
            )
            .await
            .unwrap();
        admin.close().await;
        let revoked = NativeClient::open(&target, ip).await.unwrap();
        assert_eq!(
            retry(&peer, &revoked, receipt, &scope, &secret).await,
            Some(*RECEIPT_STOP)
        );
        revoked.close().await.unwrap();
        peer.close().await;
        joining.close().await;
    }
}

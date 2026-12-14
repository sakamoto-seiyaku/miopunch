use super::{create_local_node, join_local_node};
use crate::common::spawn_local_relay_config;
use iroh::EndpointAddr;
use miocube_native::{
    admission_gate::ProtocolScope,
    genesis_recovery::GenesisCredential,
    native_network::NativeNetwork,
    network_migration::{MigrationPhase, NetworkMigration},
    offline_replica::REPLICA_ALPN,
};
use p2panda_core::Hash;
use std::{
    net::Ipv4Addr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

fn expiry() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600
}

async fn assert_migration_host(
    client: &miocube_native::native_client::NativeClient,
    attached: &std::sync::atomic::AtomicBool,
) {
    use miocube_native::file_transfer::FileError;
    use std::sync::atomic::Ordering;

    // The companion storage adapter fails closed while Conn #4 is detached.
    // Standalone storage would resolve a local downloads directory instead.
    let error = client.file_receive_folder().unwrap_err();
    assert_eq!(
        error.downcast_ref::<FileError>(),
        Some(&FileError::ServiceDisabled)
    );
    for ready in [false, true] {
        attached.store(ready, Ordering::SeqCst);
        let status = client.clipboard_status().await.unwrap();
        assert_eq!(status["capability"]["backend"], "migration-companion");
        assert_eq!(status["capability"]["read"], ready);
        assert_eq!(status["enabled"], false);
    }
    // Only Windows distinguishes service mode when probing the platform TUN.
    #[cfg(windows)]
    {
        let support = miocube_native::virtual_network::tun::platform_tun_support(true);
        let status = client.virtual_network_status().await;
        assert_eq!(status.supported, support.supported);
        assert_eq!(status.unsupported_reason, support.reason);
    }
}

#[tokio::test]
async fn migrated_and_restored_runtimes_keep_host_adapters_and_the_current_device_name() {
    use miocube_native::{
        clipboard::ClipboardCapability,
        native_client::{NativeClient, NativeHostCapabilities},
        resources::ResourceConfig,
        windows_service::ServiceFileDataHub,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let dir = tempfile::tempdir().unwrap();
    let (relay, _, resources) = spawn_local_relay_config(true).await;
    let source_path = dir.path().join("source");
    let attached = Arc::new(AtomicBool::new(false));
    let host = NativeHostCapabilities {
        file_storage: Some(Arc::new(ServiceFileDataHub::new()).into_native_file_transfer_backend()),
        clipboard_probe: Some(Arc::new({
            let attached = attached.clone();
            move || {
                if attached.load(Ordering::SeqCst) {
                    ClipboardCapability::available("migration-companion")
                } else {
                    ClipboardCapability::unavailable("migration-companion", "detached")
                }
            }
        })),
        windows_service: true,
    };
    let mut source_resources = resources.clone();
    source_resources.tcp_direct_disabled = true;
    let mover = host
        .clone()
        .create(
            &source_path,
            Ipv4Addr::LOCALHOST,
            source_resources.clone(),
            None,
        )
        .await
        .unwrap();
    assert_migration_host(&mover, &attached).await;
    let destination = NativeClient::create_with_resources(
        dir.path().join("destination"),
        Ipv4Addr::LOCALHOST,
        resources,
    )
    .await
    .unwrap();
    for node in [&mover, &destination] {
        node.export_recovery_card(Some("test-passphrase"))
            .await
            .unwrap();
        node.acknowledge_recovery_saved().await.unwrap();
    }

    // Keep an old-network member available for the signed departure receipt.
    #[cfg(unix)]
    let source_peer = {
        let code = mover.issue_precode(expiry(), Some(1)).await.unwrap();
        let peer = NativeClient::join_with_resources(
            dir.path().join("source-peer"),
            &code,
            Ipv4Addr::LOCALHOST,
            source_resources.clone(),
        )
        .await
        .unwrap();
        assert_eq!(
            peer.request_admission(&code).await.unwrap(),
            miocube_native::manual_admission::AdmissionStage::Complete
        );
        mover.ping(peer.address()).await.unwrap();
        // Contact observations are saved asynchronously. The new runtime
        // needs a durable route back to this peer after the handoff.
        tokio::time::timeout(Duration::from_secs(5), async {
            while !source_path
                .join("member.contacts.json")
                .try_exists()
                .unwrap()
            {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .expect("old member contact was not saved");
        peer
    };

    mover
        .set_device_display_name("Before migration")
        .await
        .unwrap();
    let id = mover.status().await.node.node_id;
    let invitation = destination.invitation().await.unwrap();
    mover.begin_network_migration(&invitation).await.unwrap();
    let request = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some((request, name)) = destination
                .requests_with_display_names()
                .await
                .unwrap()
                .pop()
            {
                assert_eq!(request.applicant, id);
                assert_eq!(name.as_deref(), Some("Before migration"));
                break request;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();

    mover.use_system_device_name().await.unwrap();
    let machine_name = mover.status().await.display_name.unwrap();
    assert!(mover.member_links().await.member_data_relay_enabled);
    // The target has already been prepared. This edit must outlive both a
    // failed cutover and the eventual switch, without replacing target resources.
    mover.set_member_data_relay_enabled(false).await.unwrap();
    assert!(!mover.member_links().await.member_data_relay_enabled);
    // Make the validated destination fail its actual endpoint bind. Only the
    // reopened source will have a TCP listener while the target port is held.
    assert!(mover.tcp_listen_addrs().is_empty());
    let source_anchor = mover.status().await.node.anchor;
    let blocker = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let target_config = source_path.join("migration-target/resources.json");
    let mut target_resources = ResourceConfig::load(&target_config).unwrap();
    assert!(!target_resources.member_data_relay_disabled);
    target_resources.tcp_direct_disabled = false;
    target_resources.tcp_listen = Some(blocker.local_addr().unwrap());
    std::fs::write(
        &target_config,
        serde_json::to_vec(&target_resources).unwrap(),
    )
    .unwrap();
    let mut source_resources = ResourceConfig::load(&source_path.join("resources.json")).unwrap();
    source_resources.tcp_direct_disabled = false;
    source_resources.tcp_listen = Some((Ipv4Addr::LOCALHOST, 0).into());
    std::fs::write(
        source_path.join("resources.json"),
        serde_json::to_vec(&source_resources).unwrap(),
    )
    .unwrap();
    destination.approve(&request).await.unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while mover.tcp_listen_addrs().is_empty() {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("failed destination bind must restore a live source runtime");
    assert_eq!(mover.status().await.node.anchor, source_anchor);
    assert!(!mover.member_links().await.member_data_relay_enabled);
    let progress = mover.migration_progress().unwrap();
    assert_eq!(progress.phase, MigrationPhase::Validated);
    assert!(!progress.switched);
    assert_migration_host(&mover, &attached).await;
    drop(blocker);
    tokio::time::timeout(Duration::from_secs(20), async {
        while !mover
            .migration_progress()
            .is_some_and(|progress| progress.switched)
        {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();

    assert_migration_host(&mover, &attached).await;
    let status = mover.status().await;
    assert!(!mover.member_links().await.member_data_relay_enabled);
    let mut expected_resources = target_resources;
    expected_resources.member_data_relay_disabled = true;
    assert_eq!(
        ResourceConfig::load(&target_config).unwrap(),
        expected_resources
    );
    assert_eq!(status.node.node_id, id);
    assert_eq!(status.node.anchor, destination.status().await.node.anchor);
    assert_eq!(status.display_name.as_deref(), Some(machine_name.as_str()));
    assert!(!status.has_device_alias);
    let rejected = dir.path().join("premature-replacement");
    let error = mover
        .prepare_node_replacement(&rejected, "test-passphrase")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("old-network departure"));
    assert!(!rejected.exists());
    assert!(
        !source_path
            .join("migration-target/replacement.source")
            .exists()
    );
    let mover = host.open(&source_path, Ipv4Addr::LOCALHOST).await.unwrap();
    assert_migration_host(&mover, &attached).await;
    assert!(!mover.member_links().await.member_data_relay_enabled);
    mover.set_member_data_relay_enabled(true).await.unwrap();
    assert!(mover.member_links().await.member_data_relay_enabled);
    assert_eq!(
        mover.migration_progress().unwrap().source_exit,
        miocube_native::native_client::SourceExit::GenesisConfirmationRequired
    );
    assert_eq!(
        mover.ping(destination.address()).await.unwrap()["reply"],
        "PONG"
    );
    let status = mover.status().await;
    assert_eq!(status.display_name.as_deref(), Some(machine_name.as_str()));
    assert!(!status.has_device_alias);
    #[cfg(unix)]
    let delivery = {
        use miocube_native::native_client::SourceExit;

        let progress = mover.migration_progress().unwrap();
        assert_eq!(progress.phase, MigrationPhase::Switched);
        assert_eq!(
            progress.source_exit,
            SourceExit::GenesisConfirmationRequired
        );
        let recipient = source_peer.status().await.node.node_id;
        let confirmed = mover.confirm_migration_source_exit(None).await.unwrap();
        let SourceExit::PendingDelivery { record } = confirmed.source_exit else {
            panic!("expected the signed departure record: {confirmed:?}");
        };
        let receipt = SourceExit::Delivered { record, recipient };
        tokio::time::timeout(Duration::from_secs(20), async {
            while mover.migration_progress().unwrap().source_exit != receipt {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .expect("old member did not acknowledge source exit");
        source_peer.close().await.unwrap();
        miocube_types::host_ipc::LocalApiSourceExit::Delivered {
            record: miocube_types::DigestId::from_bytes(*record.as_bytes()),
            recipient: miocube_types::VerifyingKeyId::from_bytes(*recipient.as_bytes()),
        }
    };
    mover.close().await.unwrap();
    destination.close().await.unwrap();
    relay.shutdown().await.unwrap();
    #[cfg(unix)]
    retry_migrated_export_over_uds(&source_path, id, status.node.anchor, delivery).await;
}

#[cfg(unix)]
async fn retry_migrated_export_over_uds(
    profile: &std::path::Path,
    id: p2panda_core::VerifyingKey,
    destination: miocube_native::management_auth::NetworkAnchor,
    delivery: miocube_types::host_ipc::LocalApiSourceExit,
) {
    use miocube_native::{
        client_host::HostLease,
        local_api::{archive, connect_and_call},
        node_backup::{NodeBackup, ReplacementPackage},
        resources::ResourceConfig,
        unix_local_api::{
            CancellationToken, UnixDaemonConfig, connect_unix_socket, run_unix_daemon,
            test_fail_directory_sync,
        },
    };
    use miocube_types::host_ipc::{
        ArchiveOperation, LocalApiAccessTier, LocalApiAdminAction as Action,
        LocalApiAdminResult as ResultDto, LocalApiErrorCode, LocalApiMigrationPhase,
        LocalApiMigrationProgressDto, LocalApiRequest as Request, LocalApiResponse as Response,
        LocalApiStage,
    };
    use std::{fs, io, net::TcpListener};

    async fn assert_down(caller: &mut tokio::net::UnixStream) {
        let Response::Status { snapshot } =
            connect_and_call(caller, Request::Status).await.unwrap()
        else {
            panic!("missing paused status");
        };
        assert_eq!(snapshot.access_tier, LocalApiAccessTier::Admin);
        assert_eq!(snapshot.stage, LocalApiStage::Down);
    }

    const PASSPHRASE: &str = "replacement-retry-passphrase";
    let config = UnixDaemonConfig {
        data_dir: profile.to_owned(),
        socket_path: profile.parent().unwrap().join("run/api.sock"),
        operator_uid: None,
    };
    let start = || async {
        let shutdown = CancellationToken::new();
        let mut daemon = tokio::spawn(run_unix_daemon(config.clone(), shutdown.clone()));
        let stream = tokio::select! {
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
        (shutdown, daemon, stream)
    };
    let export = || Request::OpenArchive {
        operation: ArchiveOperation::ReplacementExport,
        passphrase: PASSPHRASE.to_owned().into(),
    };
    let (shutdown, daemon, mut caller) = start().await;
    let Response::Status { snapshot } = connect_and_call(&mut caller, Request::Status)
        .await
        .unwrap()
    else {
        panic!("missing migrated status");
    };
    assert_eq!(snapshot.access_tier, LocalApiAccessTier::Admin);
    assert_eq!(snapshot.stage, LocalApiStage::Running);
    assert_eq!(snapshot.network_id, Some(destination.into()));
    assert_eq!(
        snapshot.node_id,
        Some(miocube_types::NodeId::from_bytes(*id.as_bytes()))
    );
    let response = connect_and_call(
        &mut caller,
        Request::AdminAction {
            action: Action::MigrationStatus,
        },
    )
    .await
    .unwrap();
    let Response::AdminAction {
        result: ResultDto::MigrationStatus { progress },
    } = response
    else {
        panic!("missing migration evidence after daemon restart: {response:?}");
    };
    assert_eq!(
        progress,
        Some(LocalApiMigrationProgressDto {
            phase: LocalApiMigrationPhase::SourceExited,
            destination: destination.into(),
            source_exit: delivery,
        })
    );

    let target = profile.join("migration-target");
    let marker = target.join("replacement.source");
    let address = ResourceConfig::load(&target.join("resources.json"))
        .unwrap()
        .tcp_listen
        .unwrap();
    let online = connect_and_call(
        &mut caller,
        Request::OpenArchive {
            operation: ArchiveOperation::BackupExport,
            passphrase: PASSPHRASE.to_owned().into(),
        },
    )
    .await
    .unwrap();
    let Response::ArchiveReady { length } = online else {
        panic!("missing online archive header: {online:?}");
    };
    let envelope = archive::receive(&mut caller, length).await.unwrap();
    let online = NodeBackup::import_encrypted(&envelope, PASSPHRASE).unwrap();
    assert_eq!(online.node.identity(), id);
    assert_eq!(online.node.network, destination);
    assert!(!marker.try_exists().unwrap());
    assert!(matches!(
        connect_and_call(&mut caller, Request::Status).await.unwrap(),
        Response::Status { snapshot } if snapshot.stage == LocalApiStage::Running
    ));
    assert_eq!(
        TcpListener::bind(address).unwrap_err().kind(),
        io::ErrorKind::AddrInUse
    );

    // Fail the active directory's flush after no-overwrite publication.
    // An error response carries no archive for the CLI to save.
    let flush = test_fail_directory_sync(&target);
    let failure = connect_and_call(&mut caller, export()).await.unwrap();
    assert!(
        matches!(
            failure,
            Response::Error { code: LocalApiErrorCode::Internal, ref message }
                if message.contains("durability could not be confirmed")
        ),
        "{failure:?}"
    );
    let pause = fs::read(&marker).unwrap();
    let state: serde_json::Value = serde_json::from_slice(&pause).unwrap();
    let package: ReplacementPackage = serde_json::from_value(state["package"].clone()).unwrap();
    assert_eq!(package.identity, id);
    assert_eq!(package.network, destination);
    assert!(!profile.join("replacement.source").exists());
    assert_down(&mut caller).await;
    assert!(HostLease::acquire(profile).is_err());
    // The runtime really released its listener. Reserve it through restart
    // and retry: a second active endpoint could not bind this address.
    let _listener = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match TcpListener::bind(address) {
                Ok(listener) => break listener,
                Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(err) => panic!("could not reserve the retired listener: {err}"),
            }
        }
    })
    .await
    .expect("replacement did not retire the running endpoint");
    let failure = connect_and_call(&mut caller, export()).await.unwrap();
    assert!(
        matches!(
            failure,
            Response::Error { code: LocalApiErrorCode::Internal, ref message }
                if message == "could not export the paused replacement source"
        ),
        "{failure:?}"
    );
    assert_eq!(fs::read(&marker).unwrap(), pause);
    assert_down(&mut caller).await;
    drop(caller);
    shutdown.cancel();
    daemon.await.unwrap().unwrap();

    let (shutdown, daemon, mut caller) = start().await;
    assert_down(&mut caller).await;
    assert!(HostLease::acquire(profile).is_err());
    drop(flush);
    assert!(matches!(
        connect_and_call(&mut caller, Request::Up).await.unwrap(),
        Response::Error {
            code: LocalApiErrorCode::Internal,
            ..
        }
    ));
    assert_down(&mut caller).await;
    let response = connect_and_call(&mut caller, export()).await.unwrap();
    let Response::ArchiveReady { length } = response else {
        panic!("offline replacement export failed: {response:?}");
    };
    let envelope = archive::receive(&mut caller, length).await.unwrap();
    let backup = NodeBackup::import_encrypted(&envelope, PASSPHRASE).unwrap();
    assert_eq!(backup.package.id, package.id);
    assert_eq!(backup.package, package);
    assert_eq!(backup.node.identity(), id);
    assert_eq!(backup.node.network, destination);
    assert_down(&mut caller).await;
    drop(caller);
    shutdown.cancel();
    daemon.await.unwrap().unwrap();
    assert_eq!(fs::read(marker).unwrap(), pause);
}

#[tokio::test]
async fn expired_migration_reopens_and_only_an_explicit_fresh_code_spends_a_use() {
    use miocube_native::{
        native_client::{NativeClient, SourceExit},
        service_policy::now,
    };

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source");
    let (relay, _, resources) = spawn_local_relay_config(true).await;
    let source = NativeClient::create_with_resources(&path, Ipv4Addr::LOCALHOST, resources.clone())
        .await
        .unwrap();
    let destination = NativeClient::create_with_resources(
        dir.path().join("destination"),
        Ipv4Addr::LOCALHOST,
        resources,
    )
    .await
    .unwrap();
    for node in [&source, &destination] {
        node.export_recovery_card(Some("test-passphrase"))
            .await
            .unwrap();
        node.acknowledge_recovery_saved().await.unwrap();
    }
    let identity = source.status().await.node;
    let expires = now() + 3;
    let old = destination.issue_precode(expires, Some(1)).await.unwrap();
    destination.close().await.unwrap();
    // Confirm while valid, but keep the sole redeemer offline until expiry.
    assert!(now() < expires);
    source.begin_network_migration(&old).await.unwrap();
    let old_request = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(attempt) = source.migration_progress().unwrap().admission {
                break attempt.request_id;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    while now() <= expires {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let destination = NativeClient::open(dir.path().join("destination"), Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let fresh = destination.issue_precode(expiry(), Some(1)).await.unwrap();
    assert!(source.begin_network_migration(&old).await.is_err());
    source.close().await.unwrap();
    let source = NativeClient::open(&path, Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let progress = source.migration_progress().unwrap();
    assert_eq!(progress.admission.unwrap().request_id, old_request);
    assert!(!progress.switched);
    assert_eq!(source.status().await.node.anchor, identity.anchor);
    source.issue_precode(expiry(), Some(1)).await.unwrap();
    assert_eq!(destination.precode_uses(&old).await.unwrap(), 0);
    assert_eq!(destination.precode_uses(&fresh).await.unwrap(), 0);

    let renewed = source.begin_network_migration(&fresh).await.unwrap();
    let request = renewed.admission.unwrap().request_id;
    assert_ne!(request, old_request);
    assert_eq!(renewed.destination, progress.destination);
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let current = source.migration_progress().unwrap();
            assert_eq!(current.admission.unwrap().request_id, request);
            if current.switched {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(source.status().await.node.node_id, identity.node_id);
    assert_eq!(source.status().await.node.anchor, progress.destination);
    assert!(source.begin_network_migration(&old).await.is_err());
    // There is no old-network peer to acknowledge the signed departure.
    let confirmed = source.confirm_migration_source_exit(None).await.unwrap();
    assert!(matches!(
        confirmed.source_exit,
        SourceExit::PendingDelivery { .. }
    ));
    let archive = dir.path().join("undelivered");
    let error = source
        .prepare_node_replacement(&archive, "test-passphrase")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("old-network departure"));
    assert!(!archive.exists());
    let source = NativeClient::open(&path, Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    assert_eq!(
        source.migration_progress().unwrap().source_exit,
        confirmed.source_exit
    );
    assert_eq!(
        source.ping(destination.address()).await.unwrap()["reply"],
        "PONG"
    );
    assert_eq!(destination.precode_uses(&old).await.unwrap(), 0);
    assert_eq!(destination.precode_uses(&fresh).await.unwrap(), 1);
    source.close().await.unwrap();
    destination.close().await.unwrap();
    relay.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejected_client_migration_releases_retry_and_replacement_after_reopen() {
    use miocube_native::{admission_progress::ApplicationProgress, native_client::NativeClient};
    let dir = tempfile::tempdir().unwrap();
    let (relay, _, resources) = spawn_local_relay_config(true).await;
    let create = |name: &'static str| {
        NativeClient::create_with_resources(
            dir.path().join(name),
            Ipv4Addr::LOCALHOST,
            resources.clone(),
        )
    };
    let mut mover = create("source").await.unwrap();
    let destination = create("destination").await.unwrap();
    let other = create("other").await.unwrap();
    for (name, node) in [
        ("source.card", &mover),
        ("destination.card", &destination),
        ("other.card", &other),
    ] {
        node.export_recovery_card_to(dir.path().join(name), Some("test-passphrase"))
            .await
            .unwrap();
        node.acknowledge_recovery_saved().await.unwrap();
    }
    let card = miocube_native::recovery_card::RecoveryCard::import_encrypted(
        &std::fs::read_to_string(dir.path().join("source.card")).unwrap(),
        "test-passphrase",
    )
    .unwrap();
    assert_eq!(card.anchor(), mover.status().await.node.anchor);
    let invitation = destination.invitation().await.unwrap();
    let other_invitation = other.invitation().await.unwrap();
    let mut previous = None;
    for (index, (target, invitation)) in [
        (&destination, &invitation),
        (&destination, &invitation),
        (&other, &other_invitation),
    ]
    .into_iter()
    .enumerate()
    {
        mover
            .begin_network_migration(invitation)
            .await
            .expect("rejected migration releases this source");
        assert!(
            mover.begin_network_migration(invitation).await.is_err(),
            "an unfinished attempt still owns the migration"
        );
        let request = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some(request) = target.requests().await.unwrap().pop() {
                    break request;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap();
        assert_ne!(previous, Some(request.request_id));
        previous = Some(request.request_id);
        target.reject(&request).await.unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if mover
                    .migration_progress()
                    .and_then(|p| p.admission)
                    .is_some_and(|a| {
                        a.request_id == request.request_id
                            && a.progress == ApplicationProgress::Rejected
                    })
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap();
        // First retry takes over the existing worker. The next retry loads an
        // existing rejected store with no restart marker, as older clients did.
        if index != 0 {
            mover.close().await.unwrap();
            mover = NativeClient::open(dir.path().join("source"), Ipv4Addr::LOCALHOST)
                .await
                .unwrap();
        }
        let progress = mover.migration_progress().unwrap();
        assert!(!progress.switched);
        assert_eq!(
            progress.admission.unwrap().progress,
            ApplicationProgress::Rejected
        );
    }
    // Reconstruct the three observable process-stop states of an explicitly
    // confirmed retry. Reopening must finish that intent before its worker can
    // reuse the rejected target or start an admission against the old network.
    for gap in 0..3 {
        mover.close().await.unwrap();
        let source = dir.path().join("source");
        let (target, next) = if gap == 1 {
            (&other, &other_invitation)
        } else {
            (&destination, &invitation)
        };
        let encoded = next.encode().unwrap();
        std::fs::write(source.join("migration.restart"), &encoded).unwrap();
        if gap >= 1 {
            std::fs::remove_dir_all(source.join("migration-target")).unwrap();
        }
        if gap == 2 {
            std::fs::write(source.join("migration.invitation"), &encoded).unwrap();
        }
        mover = NativeClient::open(&source, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let request = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some(request) = target.requests().await.unwrap().pop() {
                    break request;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap();
        assert_ne!(previous, Some(request.request_id));
        previous = Some(request.request_id);
        assert!(!source.join("migration.restart").exists());
        target.reject(&request).await.unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if mover
                    .migration_progress()
                    .and_then(|p| p.admission)
                    .is_some_and(|a| {
                        a.request_id == request.request_id
                            && a.progress == ApplicationProgress::Rejected
                    })
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap();
    }
    mover.close().await.unwrap();
    mover = NativeClient::open(dir.path().join("source"), Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    let backup = dir.path().join("replacement.json");
    mover
        .prepare_node_replacement(&backup, "test-passphrase")
        .await
        .unwrap();
    assert!(backup.is_file());
    destination.close().await.unwrap();
    other.close().await.unwrap();
    relay.shutdown().await.unwrap();
}
fn address(e: &iroh::endpoint::RestrictedEndpoint) -> EndpointAddr {
    EndpointAddr::new(e.id()).with_ip_addr(*e.addr().ip_addrs().next().unwrap())
}
fn credential(p: &std::path::Path) -> GenesisCredential {
    let b = std::fs::read(p.join("genesis.credential")).unwrap();
    GenesisCredential::from_saved(
        b[..32].try_into().unwrap(),
        Hash::from_bytes(b[32..].try_into().unwrap()),
    )
}
async fn server(node: &NativeNetwork) -> iroh::endpoint::RestrictedEndpoint {
    node.admission_gate()
        .register_protocol(REPLICA_ALPN, ProtocolScope::Member);
    let e = node.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
    e.set_alpns(vec![
        REPLICA_ALPN.to_vec(),
        miocube_native::admission_gate::ADMISSION_REQUEST_ALPN.to_vec(),
    ]);
    e
}

#[tokio::test]
async fn source_works_until_saved_target_member_data_then_switch_and_exit() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("device");
    let mut source = create_local_node(&p).await;
    let mut peer = join(&mut source, &dir.path().join("source-peer")).await;
    let old = source.status();
    let mut target = create_local_node(dir.path().join("target-admin")).await;
    let code = target.issue_precode(expiry(), Some(1)).await.unwrap();
    let te = server(&target).await;
    let mut migration = NetworkMigration::prepare(source, code.invitation())
        .await
        .unwrap();
    assert_eq!(migration.phase(), MigrationPhase::Preparing);
    assert_eq!(migration.active().status(), old);
    assert_eq!(migration.target_status().node_id, old.node_id);
    let (r, s) = tokio::join!(migration.redeem_target(address(&te), &code), async {
        let c = std::sync::Arc::new(
            te.accept()
                .await
                .unwrap()
                .accept_control()
                .unwrap()
                .await
                .unwrap(),
        );
        let result = target.serve_precode_admission(&c).await;
        c.closed().await;
        result
    });
    r.unwrap();
    s.unwrap();
    assert_eq!(migration.phase(), MigrationPhase::MaterialsSaved);
    assert_eq!(migration.active().status(), old);
    replicate(migration.active(), &mut peer).await;
    let (r, s) = tokio::join!(migration.validate_target(address(&te)), async {
        let c = te.accept().await.unwrap().await.unwrap();
        let result = target.serve_replica(&c).await;
        c.closed().await;
        result
    });
    assert!(r.unwrap().complete());
    s.unwrap();
    assert_eq!(migration.phase(), MigrationPhase::Validated);
    let source_endpoint = server(migration.active()).await;
    let peer_endpoint = server(&peer).await;
    let (old_client, old_server) = tokio::join!(
        peer_endpoint.connect(address(&source_endpoint), REPLICA_ALPN),
        async { source_endpoint.accept().await.unwrap().await }
    );
    let old_client = old_client.unwrap();
    let old_server = old_server.unwrap();
    let mut session = migration.begin_source_management_session();
    migration.switch(&mut session).await.unwrap();
    assert_eq!(migration.phase(), MigrationPhase::Switched);
    tokio::time::timeout(Duration::from_secs(3), old_client.closed())
        .await
        .unwrap();
    assert!(
        old_server.close_reason().is_some(),
        "source sessions end at switch"
    );
    source_endpoint.close().await;
    peer_endpoint.close().await;
    assert_eq!(migration.active().status().anchor, target.status().anchor);
    migration
        .confirm_source_exit(&mut session, credential(&p), Duration::from_secs(60))
        .unwrap();
    migration.finish_source_exit(&mut session).await.unwrap();
    assert_eq!(migration.phase(), MigrationPhase::SourceExited);
    assert_eq!(migration.active().status().node_id, old.node_id);
    assert_eq!(target.precode_usage(&code).await.unwrap(), 1);
    migration.close().await;
    let migration = NetworkMigration::open(&p).await.unwrap();
    assert_eq!(migration.phase(), MigrationPhase::SourceExited);
    assert_eq!(migration.active().status().anchor, target.status().anchor);
    assert!(NativeNetwork::open(&p).await.is_err());
    migration.close().await;
    te.close().await;
    target.close().await;
    peer.close().await;
}

async fn join(admin: &mut NativeNetwork, path: &std::path::Path) -> NativeNetwork {
    let code = admin.issue_precode(expiry(), Some(1)).await.unwrap();
    let mut node = join_local_node(path, code.invitation()).await;
    let ae = server(admin).await;
    let ne = node.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
    let (c, s) = tokio::join!(
        ne.connect_control(
            address(&ae),
            miocube_native::admission_gate::ADMISSION_REQUEST_ALPN
        ),
        async { ae.accept().await.unwrap().accept_control().unwrap().await }
    );
    let c = std::sync::Arc::new(c.unwrap());
    let s = std::sync::Arc::new(s.unwrap());
    let (r, t) = tokio::join!(
        async {
            let miocube_native::manual_admission::ManualExchange::Materials(d) =
                node.request_precode_admission(&c, &code).await.unwrap()
            else {
                panic!("materials")
            };
            node.complete_manual_admission(d).await
        },
        admin.serve_precode_admission(&s)
    );
    r.unwrap();
    t.unwrap();
    ne.close().await;
    ae.close().await;
    node
}
async fn replicate(source: &NativeNetwork, receiver: &mut NativeNetwork) {
    let se = server(source).await;
    let re = server(receiver).await;
    let (c, s) = tokio::join!(re.connect(address(&se), REPLICA_ALPN), async {
        se.accept().await.unwrap().await
    });
    let c = c.unwrap();
    let s = s.unwrap();
    let (r, t) = tokio::join!(receiver.sync_replica(&c), source.serve_replica(&s));
    assert!(r.unwrap().complete());
    t.unwrap();
    re.close().await;
    se.close().await;
}

#[tokio::test]
async fn admission_only_target_cannot_switch_and_formal_exit_cannot_roll_back() {
    use miocube_native::admission_gate::ADMISSION_REQUEST_ALPN;
    use miocube_native::network_migration::MigrationError;
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("source");
    let source = create_local_node(&p).await;
    let old = source.status();
    let mut target = create_local_node(dir.path().join("target")).await;
    let code = target.issue_precode(expiry(), Some(1)).await.unwrap();
    let te = server(&target).await;
    let mut migration = NetworkMigration::prepare(source, code.invitation())
        .await
        .unwrap();
    let (r, s) = tokio::join!(migration.redeem_target(address(&te), &code), async {
        let c = std::sync::Arc::new(
            te.accept()
                .await
                .unwrap()
                .accept_control()
                .unwrap()
                .await
                .unwrap(),
        );
        let result = target.serve_precode_admission(&c).await;
        c.closed().await;
        result
    });
    r.unwrap();
    s.unwrap();
    te.close().await;
    let (relay, url, mut config) = spawn_local_relay_config(false).await;
    config.member_data_relay_disabled = true;
    migration.configure_target_resources(&config).unwrap();
    target.save_resource_configuration(&config).unwrap();
    let te = target
        .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    // The destination is online through the relay but serves only enrollment.
    // A successful retry must not stand in for a member LogSync validation.
    te.endpoint()
        .set_alpns(vec![ADMISSION_REQUEST_ALPN.to_vec()]);
    tokio::time::timeout(Duration::from_secs(8), te.endpoint().online())
        .await
        .unwrap();
    let route = EndpointAddr::new(te.endpoint().id()).with_relay_url(url.parse().unwrap());
    let (r, s) = tokio::join!(migration.redeem_target(route.clone(), &code), async {
        let c = std::sync::Arc::new(
            te.endpoint()
                .accept()
                .await
                .unwrap()
                .accept_control()
                .unwrap()
                .await
                .unwrap(),
        );
        let result = target.serve_precode_admission(&c).await;
        c.closed().await;
        result
    });
    r.unwrap();
    s.unwrap();
    assert_eq!(target.precode_usage(&code).await.unwrap(), 1);
    assert!(matches!(
        migration.validate_target(route).await,
        Err(MigrationError::Path)
    ));
    let mut session = migration.begin_source_management_session();
    assert!(migration.switch(&mut session).await.is_err());
    assert_eq!(migration.active().status(), old);
    assert_eq!(migration.phase(), MigrationPhase::MaterialsSaved);
    te.close().await;
    relay.shutdown().await.unwrap();
    config.replacement = Some(vec![]);
    config.udp_direct_disabled = false;
    migration.configure_target_resources(&config).unwrap();
    target.save_resource_configuration(&config).unwrap();
    let te = server(&target).await;
    let (r, s) = tokio::join!(migration.validate_target(address(&te)), async {
        let c = te.accept().await.unwrap().await.unwrap();
        let result = target.serve_replica(&c).await;
        c.closed().await;
        result
    });
    r.unwrap();
    s.unwrap();
    migration.switch(&mut session).await.unwrap();
    migration
        .confirm_source_exit(&mut session, credential(&p), Duration::from_secs(60))
        .unwrap();
    migration.finish_source_exit(&mut session).await.unwrap();
    migration.close().await;
    // Roll back only progress, retaining the signed durable departure. Never
    // restore membership from the old invitation or old active-state choice.
    std::fs::remove_file(p.join("migration.switched")).unwrap();
    std::fs::remove_file(p.join("migration.exited")).unwrap();
    assert!(NetworkMigration::open(&p).await.is_err());
    assert!(NativeNetwork::open(&p).await.is_err());
    te.close().await;
    target.close().await;
}

#[tokio::test]
async fn same_key_histories_and_permissions_remain_independent() {
    use miocube_native::daily_management::{ManagementAction, ManagementError};
    use miocube_native::management_auth::ManagementExtension;
    use miocube_native::network_migration::MigrationError;
    use p2panda_auth::Access;
    use p2panda_core::{Header, SigningKey};
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("source");
    let tp = dir.path().join("target");
    let mut source = create_local_node(&p).await;
    let id = source.status().node_id;
    let mut ss = source.begin_management_session();
    let source_record = source
        .manage(
            &mut ss,
            ManagementAction::AddMember(SigningKey::generate().verifying_key()),
        )
        .await
        .unwrap()
        .record;
    let mut target = create_local_node(&tp).await;
    let mut target_peer = join(&mut target, &dir.path().join("target-peer")).await;
    let code = target.issue_precode(expiry(), Some(1)).await.unwrap();
    let te = server(&target).await;
    let mut m = NetworkMigration::prepare(source, code.invitation())
        .await
        .unwrap();
    let (r, s) = tokio::join!(m.redeem_target(address(&te), &code), async {
        let c = std::sync::Arc::new(
            te.accept()
                .await
                .unwrap()
                .accept_control()
                .unwrap()
                .await
                .unwrap(),
        );
        let r = target.serve_precode_admission(&c).await;
        c.closed().await;
        r
    });
    r.unwrap();
    s.unwrap();
    assert!(m.target_status().members.contains(&(id, Access::read())));
    assert!(!m.target_status().members.contains(&(id, Access::manage())));
    assert!(m.source_status().members.contains(&(id, Access::manage())));
    // Explicit destination genesis action, independent of the source role.
    let mut ts = target.begin_management_session();
    target
        .confirm_genesis_action(
            &mut ts,
            credential(&tp),
            ManagementAction::AppointAdministrator(id),
            Duration::from_secs(60),
        )
        .unwrap();
    target
        .manage(&mut ts, ManagementAction::AppointAdministrator(id))
        .await
        .unwrap();
    let (r, s) = tokio::join!(m.validate_target(address(&te)), async {
        let c = te.accept().await.unwrap().await.unwrap();
        let r = target.serve_replica(&c).await;
        c.closed().await;
        r
    });
    r.unwrap();
    s.unwrap();
    let mut ss = m.begin_source_management_session();
    m.switch(&mut ss).await.unwrap();
    assert_eq!(m.phase(), MigrationPhase::Switched);
    assert_eq!(m.active().status().anchor, target.status().anchor);
    assert!(
        matches!(
            m.finish_source_exit(&mut ss).await,
            Err(MigrationError::Management(
                ManagementError::ElevationRequired
            ))
        ),
        "switching the destination does not authorize an old administrator's departure"
    );
    assert_eq!(m.phase(), MigrationPhase::Switched);
    assert!(m.source_status().members.contains(&(id, Access::manage())));
    assert!(
        matches!(
            m.confirm_source_exit(&mut ss, credential(&tp), Duration::from_secs(60)),
            Err(MigrationError::Management(
                ManagementError::InvalidCredential
            ))
        ),
        "destination genesis cannot authorize source departure"
    );
    m.confirm_source_exit(&mut ss, credential(&p), Duration::from_secs(60))
        .unwrap();
    m.finish_source_exit(&mut ss).await.unwrap();
    assert_eq!(m.phase(), MigrationPhase::SourceExited);
    assert!(
        !m.source_status()
            .members
            .iter()
            .any(|(member, _)| *member == id)
    );
    let source_count = m.source_status().applied_count;
    m.finish_source_exit(&mut ss).await.unwrap();
    assert_eq!(m.source_status().applied_count, source_count);
    let mut session = m.active().begin_management_session();
    let target_record = m
        .active_mut()
        .manage(
            &mut session,
            ManagementAction::AddMember(SigningKey::generate().verifying_key()),
        )
        .await
        .unwrap()
        .record;
    let old = m
        .source_history()
        .await
        .unwrap()
        .into_iter()
        .find(|r| Hash::digest(r.header()) == source_record)
        .unwrap();
    let new = m
        .active()
        .management_record(target_record)
        .await
        .unwrap()
        .unwrap();
    let old_header = Header::<ManagementExtension>::decode(old.header()).unwrap();
    let new_header = Header::<ManagementExtension>::decode(new.header()).unwrap();
    assert_eq!(old_header.verifying_key, new_header.verifying_key);
    assert_ne!(old_header.extensions.log_id, new_header.extensions.log_id);
    assert!(
        !new_header
            .extensions
            .group
            .dependencies
            .contains(&source_record)
    );
    assert!(
        m.active()
            .management_record(source_record)
            .await
            .unwrap()
            .is_none()
    );
    replicate(&target, &mut target_peer).await;
    replicate(m.active(), &mut target_peer).await;
    assert!(
        target_peer
            .management_record(target_record)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        target_peer
            .management_record(source_record)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        target_peer
            .ingest_management_record(old.header(), old.body())
            .await
            .is_err()
    );
    assert!(
        m.source_history()
            .await
            .unwrap()
            .iter()
            .all(|r| Hash::digest(r.header()) != target_record)
    );
    te.close().await;
    m.close().await;
    target.close().await;
    target_peer.close().await;
}

#[cfg(feature = "replica-test-hooks")]
#[tokio::test]
async fn migration_crash_worker() {
    use miocube_native::management_store::RecordCheckpoint;
    let Ok(path) = std::env::var("MIO54_WORKER_DIR") else {
        return;
    };
    let path = std::path::PathBuf::from(path);
    let mode = std::env::var("MIO54_WORKER_MODE").unwrap();
    let code = miocube_native::precode::Precode::decode(
        &std::fs::read(path.parent().unwrap().join("code"))
            .unwrap()
            .try_into()
            .unwrap(),
    )
    .unwrap();
    if mode == "prepare" {
        let source = NativeNetwork::open(&path).await.unwrap();
        let _m = NetworkMigration::prepare(source, code.invitation())
            .await
            .unwrap();
        std::process::exit(77);
    }
    let mut m = NetworkMigration::open(&path).await.unwrap();
    m.set_checkpoint_observer(|checkpoint| {
        let mode = std::env::var("MIO54_WORKER_MODE").unwrap();
        if matches!(
            (mode.as_str(), checkpoint),
            ("authorize", RecordCheckpoint::AuthorizationSaved)
                | ("secret", RecordCheckpoint::SecretSaved)
                | ("validate", RecordCheckpoint::MigrationValidated)
                | ("switch", RecordCheckpoint::MigrationSwitched)
                | (
                    "exit_record",
                    RecordCheckpoint::MigrationSourceExitCommitted
                )
        ) {
            std::process::exit(77);
        }
    });
    if matches!(mode.as_str(), "authorize" | "secret" | "complete") {
        let addr = serde_json::from_str(&std::env::var("MIO54_WORKER_ADDRESS").unwrap()).unwrap();
        m.redeem_target(addr, &code).await.unwrap();
    } else if mode == "validate" {
        let addr = serde_json::from_str(&std::env::var("MIO54_WORKER_ADDRESS").unwrap()).unwrap();
        m.validate_target(addr).await.unwrap();
    } else {
        let mut session = m.begin_source_management_session();
        if mode == "switch" {
            m.switch(&mut session).await.unwrap();
        } else {
            let source = m.source_status();
            if source
                .members
                .contains(&(source.node_id, p2panda_auth::Access::manage()))
            {
                m.confirm_source_exit(&mut session, credential(&path), Duration::from_secs(60))
                    .unwrap();
            }
            m.finish_source_exit(&mut session).await.unwrap();
        }
    }
    std::process::exit(77);
}

#[cfg(feature = "replica-test-hooks")]
#[tokio::test]
async fn process_death_at_each_durable_boundary_keeps_identity_progress_and_one_redemption() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("source");
    let source = create_local_node(&p).await;
    let old = source.status();
    source.close().await;
    let mut target = create_local_node(dir.path().join("target")).await;
    let code = target.issue_precode(expiry(), Some(1)).await.unwrap();
    std::fs::write(dir.path().join("code"), code.encode()).unwrap();
    let te = server(&target).await;
    let stages = [
        ("prepare", MigrationPhase::Preparing),
        ("authorize", MigrationPhase::PendingMaterials),
        ("secret", MigrationPhase::MaterialsSaved),
        ("complete", MigrationPhase::MaterialsSaved),
        ("validate", MigrationPhase::Validated),
        ("switch", MigrationPhase::Switched),
        ("exit_record", MigrationPhase::Switched),
        ("exit", MigrationPhase::SourceExited),
    ];
    // Libtest omits the crate component of the worker's module path.
    let (_, exact) = concat!(module_path!(), "::migration_crash_worker")
        .split_once("::")
        .unwrap();
    for (mode, phase) in stages {
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", exact, "--nocapture"])
            .env("MIO54_WORKER_DIR", &p)
            .env("MIO54_WORKER_MODE", mode)
            .env(
                "MIO54_WORKER_ADDRESS",
                serde_json::to_string(&address(&te)).unwrap(),
            )
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        if matches!(mode, "authorize" | "secret" | "complete" | "validate") {
            let serving = async {
                let incoming = te.accept().await.unwrap();
                if mode == "validate" {
                    let c = incoming.await.unwrap();
                    let result = target.serve_replica(&c).await.map_err(|e| e.to_string());
                    let _ = tokio::time::timeout(Duration::from_secs(5), c.closed()).await;
                    result
                } else {
                    let c = std::sync::Arc::new(incoming.accept_control().unwrap().await.unwrap());
                    let result = target
                        .serve_precode_admission(&c)
                        .await
                        .map(|_| ())
                        .map_err(|e| e.to_string());
                    let _ = tokio::time::timeout(Duration::from_secs(5), c.closed()).await;
                    result
                }
            };
            let (status, _served) = tokio::time::timeout(Duration::from_secs(25), async {
                tokio::join!(child.wait(), serving)
            })
            .await
            .unwrap();
            assert_eq!(status.unwrap().code(), Some(77), "{mode}");
        } else {
            assert_eq!(child.wait().await.unwrap().code(), Some(77), "{mode}");
        }
        let m = NetworkMigration::open(&p).await.unwrap();
        assert_eq!(m.phase(), phase, "{mode}");
        assert_eq!(m.active().status().node_id, old.node_id);
        assert_eq!(m.target_status().node_id, old.node_id);
        if matches!(
            phase,
            MigrationPhase::Preparing
                | MigrationPhase::PendingMaterials
                | MigrationPhase::MaterialsSaved
                | MigrationPhase::Validated
        ) {
            assert_eq!(m.active().status().anchor, old.anchor);
            assert_eq!(m.source_status().members, old.members);
        } else {
            assert_eq!(m.active().status().anchor, target.status().anchor);
        }
        if mode != "prepare" {
            assert_eq!(target.precode_usage(&code).await.unwrap(), 1, "{mode}");
        }
        println!("durable checkpoint {mode}: {phase:?}, identity preserved");
        m.close().await;
    }
    te.close().await;
    target.close().await;
}

#[tokio::test]
async fn offline_device_confirms_itself_with_fresh_invitation_and_ordinary_exit() {
    let dir = tempfile::tempdir().unwrap();
    let ap = dir.path().join("source-admin");
    let fp = dir.path().join("first");
    let lp = dir.path().join("late");
    let mut admin = create_local_node(&ap).await;
    let first = join(&mut admin, &fp).await;
    let late = join(&mut admin, &lp).await;
    let late_status = late.status();
    late.close().await;
    let mut target = create_local_node(dir.path().join("target")).await;
    let code = target.issue_precode(expiry(), Some(1)).await.unwrap();
    let expired = target
        .issue_precode(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + 1,
            Some(1),
        )
        .await
        .unwrap();
    let te = server(&target).await;
    let mut first = NetworkMigration::prepare(first, code.invitation())
        .await
        .unwrap();
    let (r, s) = tokio::join!(first.redeem_target(address(&te), &code), async {
        let c = std::sync::Arc::new(
            te.accept()
                .await
                .unwrap()
                .accept_control()
                .unwrap()
                .await
                .unwrap(),
        );
        let r = target.serve_precode_admission(&c).await;
        c.closed().await;
        r
    });
    r.unwrap();
    s.unwrap();
    let (r, s) = tokio::join!(first.validate_target(address(&te)), async {
        let c = te.accept().await.unwrap().await.unwrap();
        let r = target.serve_replica(&c).await;
        c.closed().await;
        r
    });
    r.unwrap();
    s.unwrap();
    let mut session = first.begin_source_management_session();
    first.switch(&mut session).await.unwrap();
    first.finish_source_exit(&mut session).await.unwrap();
    for record in first.source_history().await.unwrap() {
        admin
            .ingest_management_record(record.header(), record.body())
            .await
            .unwrap();
    }
    assert!(
        admin
            .status()
            .members
            .iter()
            .any(|(id, _)| *id == late_status.node_id)
    );
    assert!(
        admin
            .status()
            .members
            .iter()
            .any(|(id, _)| *id == admin.status().node_id)
    );
    let late = NativeNetwork::open(&lp).await.unwrap();
    assert_eq!(
        late.status(),
        late_status,
        "another node never migrates the offline device"
    );
    tokio::time::sleep(Duration::from_secs(2)).await;
    let mut late = NetworkMigration::prepare(late, expired.invitation())
        .await
        .unwrap();
    let (r, s) = tokio::join!(late.redeem_target(address(&te), &expired), async {
        let c = std::sync::Arc::new(
            te.accept()
                .await
                .unwrap()
                .accept_control()
                .unwrap()
                .await
                .unwrap(),
        );
        let r = target.serve_precode_admission(&c).await;
        c.closed().await;
        r
    });
    assert!(r.is_err());
    assert!(s.is_err());
    assert_eq!(late.active().status(), late_status);
    let fresh = target.issue_precode(expiry(), Some(1)).await.unwrap();
    late.use_new_target_precode(&fresh).await.unwrap();
    let (r, s) = tokio::join!(late.redeem_target(address(&te), &fresh), async {
        let c = std::sync::Arc::new(
            te.accept()
                .await
                .unwrap()
                .accept_control()
                .unwrap()
                .await
                .unwrap(),
        );
        let r = target.serve_precode_admission(&c).await;
        c.closed().await;
        r
    });
    r.unwrap();
    s.unwrap();
    assert_eq!(late.target_status().node_id, late_status.node_id);
    assert_eq!(target.precode_usage(&expired).await.unwrap(), 0);
    assert_eq!(target.precode_usage(&fresh).await.unwrap(), 1);
    late.close().await;
    first.close().await;
    te.close().await;
    target.close().await;
    admin.close().await;
}

#[tokio::test]
async fn explicit_cancel_leaves_target_without_changing_source() {
    cancel_prepared_migration(false).await;
}

#[tokio::test]
async fn cancelling_after_target_promotion_requires_target_genesis_only_once() {
    cancel_prepared_migration(true).await;
}

async fn cancel_prepared_migration(promoted: bool) {
    use miocube_native::daily_management::{ManagementAction, ManagementError};
    use miocube_native::network_migration::MigrationError;

    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("source");
    let source = create_local_node(&p).await;
    let original = source.status();
    let tp = dir.path().join("target");
    let mut target = create_local_node(&tp).await;
    let code = target.issue_precode(expiry(), Some(1)).await.unwrap();
    let te = server(&target).await;
    let mut m = NetworkMigration::prepare(source, code.invitation())
        .await
        .unwrap();
    // An unknown/in-flight approval cannot be discarded as if no target grant exists.
    assert!(m.cancel_preparation(None).await.is_err());
    let (r, s) = tokio::join!(m.redeem_target(address(&te), &code), async {
        let c = std::sync::Arc::new(
            te.accept()
                .await
                .unwrap()
                .accept_control()
                .unwrap()
                .await
                .unwrap(),
        );
        let r = target.serve_precode_admission(&c).await;
        c.closed().await;
        r
    });
    r.unwrap();
    s.unwrap();
    if promoted {
        let appoint = ManagementAction::AppointAdministrator(original.node_id);
        let mut session = target.begin_management_session();
        target
            .confirm_genesis_action(
                &mut session,
                credential(&tp),
                appoint,
                Duration::from_secs(60),
            )
            .unwrap();
        target.manage(&mut session, appoint).await.unwrap();
        let (r, s) = tokio::join!(m.validate_target(address(&te)), async {
            let c = te.accept().await.unwrap().await.unwrap();
            let result = target.serve_replica(&c).await;
            c.closed().await;
            result
        });
        r.unwrap();
        s.unwrap();

        let before = m.target_status();
        assert!(
            before
                .members
                .contains(&(original.node_id, p2panda_auth::Access::manage()))
        );
        assert!(matches!(
            m.cancel_preparation(None).await,
            Err(MigrationError::Management(
                ManagementError::ElevationRequired
            ))
        ));
        assert!(matches!(
            m.cancel_preparation(Some(credential(&p))).await,
            Err(MigrationError::Management(
                ManagementError::InvalidCredential
            ))
        ));
        assert_eq!(m.phase(), MigrationPhase::Validated);
        assert_eq!(m.target_status(), before);
        m.cancel_preparation(Some(credential(&tp))).await.unwrap();
    } else {
        m.cancel_preparation(None).await.unwrap();
    }
    assert_eq!(m.phase(), MigrationPhase::Cancelled);
    assert_eq!(m.active().status(), original);
    for record in m.cancelled_target_history().await.unwrap() {
        target
            .ingest_management_record(record.header(), record.body())
            .await
            .unwrap();
    }
    assert!(
        !target
            .status()
            .members
            .iter()
            .any(|(id, _)| *id == original.node_id)
    );
    m.close().await;
    std::fs::remove_file(p.join("migration.cancelled")).unwrap();
    let mut m = NetworkMigration::open(&p).await.unwrap();
    assert_eq!(m.phase(), MigrationPhase::Cancelling);
    let count = m.target_status().applied_count;
    m.cancel_preparation(None).await.unwrap();
    assert_eq!(
        m.target_status().applied_count,
        count,
        "resume does not sign a second leave"
    );
    assert_eq!(m.phase(), MigrationPhase::Cancelled);
    assert_eq!(m.active().status(), original);
    assert!(m.redeem_target(address(&te), &code).await.is_err());
    m.close().await;
    te.close().await;
    target.close().await;
}

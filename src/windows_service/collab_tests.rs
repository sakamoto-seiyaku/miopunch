//! Cross-platform Conn #3 (`PipeRole::UserCollab`) integration tests over `tokio::io::duplex`.

// Run the Windows snapshot and callback model without WinRT on Linux.
#[cfg(not(windows))]
#[path = "../windows_notifications.rs"]
mod windows_notifications;

// Exercise the OLE reader without COM on non-Windows test hosts.
#[cfg(not(windows))]
#[path = "../clipboard_file_reader.rs"]
mod clipboard_file_reader;

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use miocube_types::host_ipc::{
    HostControl, ServiceNodeStage, ServiceUiSnapshot, UserControlEnvelope, UserControlRequest,
    UserControlResponse, UserControlServerMessage,
};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::{
    clipboard::{
        ClipboardError, ENTRY_TTL, EntryRef, EntryVersion, FileSelectionEntry,
        FileSelectionManifest, Format, HostRevision,
    },
    clipboard_files::SelectionRoots,
    desktop_input::Point,
    desktop_stream::CtrlAltDelOutcome,
    manual_admission::AdmissionStage,
    native_client::{ClientError, NativeClient},
    native_desktop_input::{
        Capture, CaptureQueue, DesktopDragHost, DropCallbacks, FileDragSource, FocusStop,
        IncomingDrag, NativeDesktopInput, PrepareDrop,
    },
    native_file_transfer::{DragFile, DragSelection},
    service_policy::{RuleStatus, Service},
    system_clipboard::{
        ClipboardFuture, ClipboardHost, ClipboardLocalFileStream, DelayedEntry, FileChunk,
        PeerPermit, PinnedFileSelection, RenderRequest, Snapshot, SourceRead,
    },
    windows_service::{
        agent_bridge::{AgentBridgeHub, ServiceSasDispatcher},
        collab_bridge::{
            CollabAttachment, CollabClient, CollabConn, CollabHub, CollabSubsystemHandler,
        },
        collab_clipboard::{
            CompanionClipboardBackend, CompanionClipboardRunner, CompanionRemoteClipboardBridge,
            ServiceClipboardHost,
        },
        collab_drag::{
            CompanionDesktopDragHost, CompanionDragBackend, CompanionDragRunner,
            DragHostAttachAdapter, FILE_DRAG_UNAVAILABLE_ERROR,
        },
        collab_files::{
            CompanionFileDataClient, CompanionFileStorageBackend, LocalFsFileStorageBackend,
        },
        collab_proto::{CAP_CLIPBOARD_V1, CAP_FILE_DRAG_V1, CollabControl},
        config::ServiceConfig,
        ipc::{
            ControlMessage, FrameReader, IPC_VERSION, IpcFrame, PipeRole, ValidatedPipeClient,
            write_control_with_timeout, write_json_frame_with_timeout,
        },
        leases::LeaseRegistry,
        user_bridge::{ServiceLinkLog, UserBridgeHub, UserControlClient},
    },
};

#[tokio::test]
async fn conn4_checks_companion_and_lease_before_welcome_and_serves_file_rpc() {
    use miocube_types::host_ipc::FileReceiveFolderDto;

    let temp = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let leases = LeaseRegistry::new();
    let hub = UserBridgeHub::with_service_node_host(
        ServiceConfig::new(Some("MioCubeFileDataTest".into()), Some(temp.path().into())).unwrap(),
        AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
            (CtrlAltDelOutcome::Unavailable, None)
        }))),
        leases.clone(),
        ServiceLinkLog::Inactive,
        shutdown.clone(),
    );
    let open_conn4 = |pid| {
        let hub = hub.clone();
        let shutdown = shutdown.clone();
        async move {
            let (mut client, server) = tokio::io::duplex(64 * 1024);
            let task = tokio::spawn(async move {
                hub.serve_connection(
                    server,
                    ValidatedPipeClient { pid, session_id: 1 },
                    shutdown,
                    CancellationToken::new(),
                    || Some(1),
                )
                .await
            });
            write_control_with_timeout(
                &mut client,
                &ControlMessage::Hello {
                    role: PipeRole::UserFileData,
                    pid,
                    session_id: 1,
                    protocol_version: IPC_VERSION,
                },
                Duration::from_secs(2),
            )
            .await
            .unwrap();
            let response = tokio::time::timeout(
                Duration::from_secs(2),
                FrameReader::new().read_control(&mut client),
            )
            .await
            .unwrap()
            .unwrap();
            (client, response, task)
        }
    };

    let (_, response, task) = open_conn4(4234).await;
    assert!(matches!(response, ControlMessage::Shutdown { .. }));
    assert!(task.await.unwrap().is_err());
    let (control, conn1) = hub
        .connect_control_duplex(4234, 1, shutdown.clone())
        .await
        .unwrap();
    let (_, response, task) = open_conn4(9999).await;
    assert!(matches!(response, ControlMessage::Shutdown { .. }));
    assert!(task.await.unwrap().is_err());
    assert_eq!(leases.total_lease_count(), 1);

    let (pipe, response, conn4) = open_conn4(4234).await;
    assert!(matches!(
        response,
        ControlMessage::Welcome {
            protocol_version: IPC_VERSION,
            ..
        }
    ));
    assert_eq!(
        leases.total_lease_count(),
        2,
        "Welcome must follow lease acquisition"
    );
    let (_, response, task) = open_conn4(4234).await;
    assert!(
        matches!(response, ControlMessage::Shutdown { reason: Some(reason) }
        if reason.contains("already registered"))
    );
    assert!(task.await.unwrap().is_err());

    let storage = Arc::new(LocalFsFileStorageBackend::new(Some(
        temp.path().to_path_buf(),
    )));
    let runner = CompanionFileDataClient::new(storage.clone());
    let companion_stop = CancellationToken::new();
    let companion = tokio::spawn({
        let cancel = companion_stop.clone();
        async move { runner.run(pipe, cancel).await }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !hub.file_data_hub().is_attached() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("file capability handshake");
    let chosen = temp.path().join("received");
    std::fs::create_dir(&chosen).unwrap();
    let chosen = chosen.canonicalize().unwrap();
    let folder = FileReceiveFolderDto::ChosenDirectory {
        path: chosen.clone(),
    };
    assert!(matches!(
        control
            .call(UserControlRequest::SetFileReceiveFolder { folder })
            .await
            .unwrap(),
        UserControlResponse::Ok
    ));
    assert_eq!(
        storage
            .receive_dir()
            .unwrap()
            .unwrap()
            .canonicalize()
            .unwrap(),
        chosen
    );

    control.disconnect();
    tokio::time::timeout(Duration::from_secs(2), conn4)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!hub.file_data_hub().is_attached());
    assert_eq!(leases.total_lease_count(), 0);
    companion_stop.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), companion)
        .await
        .unwrap()
        .unwrap();
    conn1.await.unwrap().unwrap();
}

#[tokio::test]
async fn conn1_clipboard_enable_uses_the_conn3_host() -> Result<(), ClientError> {
    use std::net::Ipv4Addr;

    let temp = tempfile::tempdir()?;
    let shutdown = CancellationToken::new();
    let hub = UserBridgeHub::with_service_node_host(
        ServiceConfig::new(
            Some("MioCubeClipboardHostTest".into()),
            Some(temp.path().into()),
        )?,
        AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
            (CtrlAltDelOutcome::Unavailable, None)
        }))),
        LeaseRegistry::new(),
        ServiceLinkLog::Inactive,
        shutdown.clone(),
    );
    let client = Arc::new(
        NativeClient::create_with_resources(
            temp.path().join("node"),
            Ipv4Addr::LOCALHOST,
            crate::resources::ResourceConfig {
                replacement: Some(Vec::new()),
                ..Default::default()
            },
        )
        .await?,
    );
    client
        .export_recovery_card(Some("test recovery passphrase"))
        .await?;
    client.acknowledge_recovery_saved().await?;
    let host = hub.service_node_host().unwrap();
    host.set_external_client(Some(client.clone())).await;
    let (control, conn1) = hub
        .connect_control_duplex(1001, 1, shutdown.clone())
        .await?;
    let assert_idle_capability = |status: miocube_types::clipboard::ClipboardStatus, attached| {
        assert!(!status.enabled);
        assert_eq!(status.capability.backend, "windows-service-companion");
        assert_eq!(status.capability.read, attached);
        assert_eq!(status.capability.write, attached);
    };
    assert_idle_capability(
        service_snapshot(&control)
            .await
            .clipboard
            .unwrap()
            .clipboard_status,
        false,
    );
    let detached = control
        .call(UserControlRequest::SetClipboardEnabled { enabled: true })
        .await?;
    assert!(matches!(detached, UserControlResponse::Error { message }
        if message == super::user_bridge::SERVICE_CLIPBOARD_UNAVAILABLE));

    let (companion, _messages, conn3) =
        connect_collab_pair(hub.collab_hub().clone(), shutdown.child_token()).await;
    assert!(
        companion
            .conn()
            .capabilities()
            .iter()
            .any(|cap| cap == CAP_CLIPBOARD_V1)
    );
    assert!(!hub.collab_hub().clipboard_ready());
    companion
        .conn()
        .send_control(CollabControl::ClipboardUnavailable)
        .await?;
    assert!(matches!(
        control.call(UserControlRequest::SetClipboardEnabled { enabled: true }).await?,
        UserControlResponse::Error { message, .. }
            if message == super::user_bridge::SERVICE_CLIPBOARD_UNAVAILABLE
    ));
    publish_clipboard_baseline(hub.collab_hub(), &companion, 0).await;
    assert_eq!(
        hub.collab_hub().active().unwrap().bridge_id,
        companion.conn().bridge_id()
    );
    assert_idle_capability(
        service_snapshot(&control)
            .await
            .clipboard
            .unwrap()
            .clipboard_status,
        true,
    );
    for enabled in [true, false, true] {
        let result = control
            .call(UserControlRequest::SetClipboardEnabled { enabled })
            .await?;
        assert!(matches!(result, UserControlResponse::Ok), "{result:?}");
        let status = client.runtime().clipboard.status();
        assert_eq!(status.enabled, enabled);
        if enabled {
            assert_eq!(status.capability.backend, "windows-service-companion");
        }
    }
    companion.close("test_complete").await;
    conn3.await?;
    let status = service_snapshot(&control)
        .await
        .clipboard
        .unwrap()
        .clipboard_status;
    assert_idle_capability(status, false);
    drop(client);
    control.disconnect();
    shutdown.cancel();
    conn1.await??;
    host.shutdown().await;
    Ok(())
}

async fn service_snapshot(control: &UserControlClient) -> ServiceUiSnapshot {
    let response = control
        .call(UserControlRequest::GetUiSnapshot)
        .await
        .unwrap();
    let UserControlResponse::UiSnapshot { snapshot } = response else {
        panic!("expected service snapshot, got {response:?}");
    };
    *snapshot
}

async fn admitted_file_peers(
    directory: &std::path::Path,
) -> Result<(iroh_relay::server::Server, NativeClient, NativeClient), ClientError> {
    use std::net::Ipv4Addr;

    use iroh_relay::server::{RelayConfig, Server, ServerConfig};

    use crate::resources::{Resource, ResourceConfig, ResourceTable, ResourceUse};

    let mut relay_config = ServerConfig::default();
    relay_config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
    let relay = Server::spawn(relay_config).await?;
    let resources = ResourceConfig {
        udp_direct_disabled: true,
        tcp_direct_disabled: true,
        ..ResourceConfig::with_defaults(ResourceTable {
            revision: 1,
            resources: vec![Resource {
                url: format!("http://{}/", relay.http_addr().unwrap()),
                uses: [ResourceUse::DataRelay].into(),
                limitation: "local file access test".into(),
            }],
        })
    };
    let client = NativeClient::create_with_resources(
        directory.join("node"),
        Ipv4Addr::LOCALHOST,
        resources.clone(),
    )
    .await?;
    client.mark_recovery_exported().await?;
    client.acknowledge_recovery_saved().await?;
    let invitation = client.invitation().await?;
    let peer = NativeClient::join_with_resources(
        directory.join("peer"),
        &invitation,
        Ipv4Addr::LOCALHOST,
        resources,
    )
    .await?;
    assert_eq!(
        peer.request_admission(&invitation).await?,
        AdmissionStage::AwaitingApproval
    );
    let requests = client.requests().await?;
    client.approve(&requests[0]).await?;
    assert_eq!(
        peer.request_admission(&invitation).await?,
        AdmissionStage::Complete
    );
    Ok((relay, client, peer))
}

#[tokio::test]
async fn conn1_accepts_all_five_companion_sources_before_the_first_read() -> Result<(), ClientError>
{
    use super::collab_files::TestFileSession;
    use crate::{file_transfer::FileState, native_client::FileShareItemOutcome};
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let (relay, client, peer) = admitted_file_peers(root).await?;
    let inbox = root.join("inbox");
    std::fs::create_dir(&inbox)?;
    peer.enable_files(&inbox).await?;
    peer.set_local_service_peer_rule(Service::Files, client.status().await.node.node_id, true)
        .await?;
    client.sync_services(peer.address()).await?;
    let target = peer.address().id.to_string();
    let client = Arc::new(client);
    let shutdown = CancellationToken::new();
    let leases = LeaseRegistry::new();
    let hub = UserBridgeHub::with_service_node_host(
        ServiceConfig::new(Some("MioCubeBatchTest".into()), Some(root.into()))?,
        AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
            (CtrlAltDelOutcome::Unavailable, None)
        }))),
        leases.clone(),
        ServiceLinkLog::Inactive,
        shutdown.clone(),
    );
    let host = hub.service_node_host().unwrap();
    host.set_external_client(Some(client.clone())).await;
    let (control, conn) = hub
        .connect_control_duplex(1001, 1, shutdown.clone())
        .await?;
    let release = CancellationToken::new();
    let mut storage = LocalFsFileStorageBackend::new(None);
    storage.wait_for_source = Some(release.clone());
    let storage = Arc::new(storage);
    let session = TestFileSession::start(hub.file_data_hub(), &leases, storage.clone()).await;
    let mut paths = Vec::new();
    for index in 0..5u8 {
        let path = root.join(format!("item-{index}.txt"));
        std::fs::write(&path, [index])?;
        paths.push(path);
    }
    let request = UserControlRequest::SubmitFileShare {
        peer: target.clone(),
        paths: paths.clone(),
    };
    assert!(!matches!(
        control.call(request.clone()).await?,
        UserControlResponse::Ok
    ));
    assert!(client.file_shares().is_empty());
    storage.authorize_share_paths(&target, &paths)?;
    let result = control.call(request).await?;
    assert!(matches!(result, UserControlResponse::Ok), "{result:?}");
    tokio::time::timeout(Duration::from_secs(5), async {
        while client.file_tasks().len() < 4 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let groups = client.file_shares();
    assert_eq!(groups.len(), 1);
    let items = &groups[0].items;
    assert_eq!(items.len(), 5);
    assert_eq!(
        items
            .iter()
            .filter(|item| matches!(item.outcome, FileShareItemOutcome::Queued { .. }))
            .count(),
        1
    );
    let ids = items
        .iter()
        .map(|item| &item.task_id)
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(ids.len(), 5);
    release.cancel();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let tasks = client.file_tasks();
            if tasks.len() == 5 && tasks.iter().all(|task| task.state.terminal()) {
                for task in tasks {
                    assert!(ids.contains(&task.id));
                    assert_eq!(task.state, FileState::Complete, "{task:?}");
                }
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    assert_eq!(peer.file_tasks().len(), 5);
    for (index, path) in paths.iter().enumerate() {
        assert_eq!(
            std::fs::read(inbox.join(path.file_name().unwrap()))?,
            [index as u8]
        );
    }
    session.stop().await;
    control.disconnect();
    shutdown.cancel();
    conn.await??;
    drop(client);
    host.shutdown().await;
    peer.close().await?;
    drop(relay);
    Ok(())
}

#[tokio::test]
async fn conn1_files_access_updates_policy_and_snapshot() -> Result<(), ClientError> {
    let temp = tempfile::tempdir()?;
    let shutdown = CancellationToken::new();
    let hub = UserBridgeHub::with_service_node_host(
        ServiceConfig::new(Some("MioCubeFilesAclTest".into()), Some(temp.path().into()))?,
        AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
            (CtrlAltDelOutcome::Unavailable, None)
        }))),
        LeaseRegistry::new(),
        ServiceLinkLog::Inactive,
        shutdown.clone(),
    );
    let (relay, client, peer) = admitted_file_peers(temp.path()).await?;
    let client = Arc::new(client);
    let provider_id = client.status().await.node.node_id;
    let peer_id = peer.status().await.node.node_id;

    let host = hub.service_node_host().unwrap();
    host.set_external_client(Some(client.clone())).await;
    let (control, conn1) = hub
        .connect_control_duplex(1001, 1, shutdown.clone())
        .await?;
    let clipboard = service_snapshot(&control).await.clipboard.unwrap();
    let clipboard_bytes = serde_json::to_vec(&clipboard)?;
    for allowed in [true, false, true] {
        let response = control
            .call(UserControlRequest::SetFilesAccess {
                peer: peer_id.to_string(),
                allowed,
            })
            .await?;
        assert!(matches!(response, UserControlResponse::Ok), "{response:?}");
        let status = client.service_status().await?;
        let files = status["services"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["service"] == "files")
            .unwrap();
        let policy: RuleStatus = serde_json::from_value(files["policy"].clone())?;
        assert_eq!(policy.provider, provider_id);
        assert_eq!(policy.rule.allowed.contains(&peer_id), allowed);
        assert_eq!(policy.rule.denied.contains(&peer_id), !allowed);
        let snapshot = service_snapshot(&control).await;
        let expected = if allowed {
            vec![peer_id.to_string()]
        } else {
            Vec::new()
        };
        assert_eq!(snapshot.files.unwrap().allowed_peers, expected);
        assert_eq!(
            serde_json::to_vec(&snapshot.clipboard.unwrap())?,
            clipboard_bytes
        );
    }

    // The raw peer does not initiate a full exchange. The service worker must
    // deliver the alias and the most recent ACL revision without a manual sync.
    let alias = "Service ACL test host";
    client.set_device_display_name(alias).await?;
    let expected_revision = {
        let runtime = client.runtime();
        let node = runtime.node.lock().await;
        let services = runtime.services.lock().await;
        services
            .access_shared(&node)?
            .ledger
            .rule(provider_id, Service::Files)
            .revision
    };
    assert!(expected_revision.is_some());
    tokio::time::timeout(Duration::from_secs(20), async {
        let mut ticks = tokio::time::interval(Duration::from_millis(100));
        loop {
            ticks.tick().await;
            let names = peer.status().await.member_display_names;
            let runtime = peer.runtime();
            let node = runtime.node.lock().await;
            let services = runtime.services.lock().await;
            let policy = services
                .access_shared(&node)?
                .ledger
                .rule(provider_id, Service::Files);
            if names.get(&provider_id).is_some_and(|name| name == alias)
                && policy.revision == expected_revision
            {
                assert!(policy.rule.allows_member(peer_id));
                return Ok::<(), ClientError>(());
            }
        }
    })
    .await??;
    control.disconnect();
    shutdown.cancel();
    conn1.await??;
    drop(client);
    host.shutdown().await;
    peer.close().await?;
    drop(relay);
    Ok(())
}

// ============================================================================
// Helpers
// ============================================================================

#[tokio::test]
async fn recovery_export_upgrade_rejects_legacy_on_live_conn1_and_exports_encrypted() {
    let temp = tempfile::tempdir().unwrap();
    let config =
        ServiceConfig::new(Some("MioCubeExportTest".into()), Some(temp.path().into())).unwrap();
    let agent = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
        (CtrlAltDelOutcome::Unavailable, None)
    })));
    let shutdown = CancellationToken::new();
    let hub = UserBridgeHub::with_service_node_host(
        config,
        agent,
        LeaseRegistry::new(),
        ServiceLinkLog::Inactive,
        shutdown.clone(),
    );
    let (control, server) = hub
        .connect_control_duplex(4242, 1, shutdown.clone())
        .await
        .unwrap();
    assert!(control.supports_encrypted_recovery_export());
    let legacy = control
        .call(UserControlRequest::LegacyExportRecoveryCard {
            passphrase: Default::default(),
        })
        .await
        .unwrap();
    assert!(matches!(legacy, UserControlResponse::Error { message }
        if message.starts_with("upgrade_required:")));
    assert!(matches!(
        control
            .call(UserControlRequest::Ping { seq: 42 })
            .await
            .unwrap(),
        UserControlResponse::Pong { seq: 42 },
    ));

    let created = control
        .call(UserControlRequest::CreateTeam { alias: None })
        .await
        .unwrap();
    assert!(matches!(created, UserControlResponse::Ok), "{created:?}");
    let passphrase = r#"test "quoted" recovery passphrase \"#;
    let result = control
        .call(UserControlRequest::ExportRecoveryCard {
            passphrase: passphrase.to_owned().into(),
        })
        .await
        .unwrap();
    let UserControlResponse::RecoveryCard { card_text, origin } = result else {
        panic!("expected encrypted recovery card, got {result:?}");
    };
    assert!(crate::recovery_card::RecoveryCard::import_encrypted(&card_text, passphrase).is_ok());
    assert!(matches!(
        control
            .call(UserControlRequest::AcknowledgeRecoverySaved)
            .await
            .unwrap(),
        UserControlResponse::Error { .. },
    ));
    let waiting = service_snapshot(&control).await;
    assert_eq!(waiting.stage, ServiceNodeStage::RecoveryRequired);
    assert!(!waiting.desktop_input.unwrap().capable);
    assert!(!waiting.desktop_stream.unwrap().enabled);

    // Reopen the very same profile on the same connection. Neither node ID nor
    // network anchor distinguishes this runtime from the one that rendered the card.
    let host = hub.service_node_host().unwrap();
    let original = host.active_client().unwrap();
    let directory = original.runtime().node.lock().await.directory.clone();
    host.set_external_client(None).await;
    original.retire_runtime().await.unwrap();
    drop(original);
    let reopened = NativeClient::open(directory, std::net::Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    host.set_external_client(Some(Arc::new(reopened))).await;
    let current = service_snapshot(&control).await;
    assert_eq!(current.node_id, waiting.node_id);
    assert_eq!(current.network_anchor, waiting.network_anchor);
    assert!(matches!(
        control.call(UserControlRequest::MarkRecoveryExported { origin }).await.unwrap(),
        UserControlResponse::Error { message } if message.contains("节点已切换")
    ));
    assert_eq!(
        host.active_client()
            .unwrap()
            .status()
            .await
            .recovery_exported,
        Some(false)
    );
    assert!(matches!(
        control.call(UserControlRequest::AcknowledgeRecoverySaved).await.unwrap(),
        UserControlResponse::Error { message } if message.contains("export the recovery card first")
    ));
    let UserControlResponse::RecoveryCard {
        origin: current_origin,
        ..
    } = control
        .call(UserControlRequest::ExportRecoveryCard {
            passphrase: passphrase.to_owned().into(),
        })
        .await
        .unwrap()
    else {
        panic!("expected recovery card after reopen")
    };
    assert_ne!(origin, current_origin);
    assert!(matches!(
        control
            .call(UserControlRequest::MarkRecoveryExported {
                origin: current_origin
            })
            .await
            .unwrap(),
        UserControlResponse::Ok,
    ));
    assert!(matches!(
        control
            .call(UserControlRequest::AcknowledgeRecoverySaved)
            .await
            .unwrap(),
        UserControlResponse::Ok,
    ));
    #[cfg(windows)]
    {
        use crate::local_api::LocalApiHostHooks as _;
        use miocube_types::host_ipc::{LocalApiRequest, LocalApiResponse};

        assert!(host.active_client().unwrap().desktop_input_status().capable);
        assert!(matches!(
            host.clone()
                .lifecycle(&LocalApiRequest::AcknowledgeRecoverySaved)
                .await,
            LocalApiResponse::Ok,
        ));
    }
    let ready = service_snapshot(&control).await;
    assert_eq!(ready.stage, ServiceNodeStage::Ready);
    assert!(!ready.desktop_stream.unwrap().enabled);

    control.disconnect();
    shutdown.cancel();
    server.await.unwrap().unwrap();
    host.shutdown().await;
}

#[tokio::test]
async fn old_service_welcome_never_receives_an_encrypted_export_request() {
    let (mut service, client) = tokio::io::duplex(8192);
    let server = tokio::spawn(async move {
        let mut reader = FrameReader::new();
        assert!(matches!(
            reader.read_control(&mut service).await.unwrap(),
            ControlMessage::Hello {
                role: PipeRole::UserCompanion,
                ..
            },
        ));
        let deadline = Duration::from_secs(2);
        write_control_with_timeout(
            &mut service,
            &ControlMessage::Welcome {
                service_name: "OldService".into(),
                service_pid: std::process::id(),
                active_console_session: Some(1),
                protocol_version: IPC_VERSION,
            },
            deadline,
        )
        .await
        .unwrap();
        let (_, payload) = reader.read_raw_frame(&mut service).await.unwrap();
        let request: UserControlEnvelope = serde_json::from_slice(&payload).unwrap();
        assert!(matches!(
            request.request,
            UserControlRequest::Ping { seq: 9 }
        ));
        write_json_frame_with_timeout(
            &mut service,
            &UserControlServerMessage::Response {
                request_id: request.request_id,
                result: UserControlResponse::Pong { seq: 9 },
            },
            deadline,
        )
        .await
        .unwrap();
        // Keep the old service's pipe alive through the client's response read.
        let _ = reader.read_raw_frame(&mut service).await;
    });
    let control = UserControlClient::connect_stream(client, 4242, 1)
        .await
        .unwrap();
    assert!(!control.supports_encrypted_recovery_export());
    let error = control
        .call(UserControlRequest::ExportRecoveryCard {
            passphrase: "must not reach the old service".to_owned().into(),
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("upgrade_required"));
    assert!(matches!(
        control
            .call(UserControlRequest::Ping { seq: 9 })
            .await
            .unwrap(),
        UserControlResponse::Pong { seq: 9 },
    ));
    control.disconnect();
    server.await.unwrap();
}

async fn connect_collab_pair(
    hub: Arc<CollabHub>,
    cancel: CancellationToken,
) -> (
    CollabClient,
    mpsc::Receiver<CollabControl>,
    tokio::task::JoinHandle<()>,
) {
    let pair = connect_collab_with_caps(
        hub.clone(),
        cancel,
        vec![CAP_CLIPBOARD_V1.into(), CAP_FILE_DRAG_V1.into()],
    )
    .await;
    if pair
        .0
        .conn()
        .capabilities()
        .iter()
        .any(|cap| cap == CAP_FILE_DRAG_V1)
    {
        pair.0.conn().publish_drag_ready(true).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !hub.drag_ready() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    pair
}

async fn connect_collab_with_caps(
    hub: Arc<CollabHub>,
    cancel: CancellationToken,
    caps: Vec<String>,
) -> (
    CollabClient,
    mpsc::Receiver<CollabControl>,
    tokio::task::JoinHandle<()>,
) {
    let (mut server_io, client_io) = tokio::io::duplex(256 * 1024);
    let hub_clone = hub.clone();
    let server_cancel = cancel.clone();
    let server_task = tokio::spawn(async move {
        let mut reader = FrameReader::new();
        let hello = reader.read_control(&mut server_io).await.expect("hello");
        let (session_id, pid) = match hello {
            ControlMessage::Hello {
                role: PipeRole::UserCollab,
                session_id,
                pid,
                ..
            } => (session_id, pid),
            other => panic!("expected UserCollab Hello, got {other:?}"),
        };
        write_control_with_timeout(
            &mut server_io,
            &ControlMessage::Welcome {
                service_name: "MioCubeTest".into(),
                service_pid: std::process::id(),
                active_console_session: Some(session_id),
                protocol_version: IPC_VERSION,
            },
            Duration::from_secs(2),
        )
        .await
        .expect("welcome");
        let client = ValidatedPipeClient { pid, session_id };
        let _ = hub_clone
            .serve_connection(
                server_io,
                reader,
                client,
                1,
                server_cancel.clone(),
                server_cancel.clone(),
                server_cancel,
            )
            .await;
    });

    let (client, inbox) = CollabClient::connect_stream(client_io, 1001, 1, caps, cancel)
        .await
        .expect("CollabClient connect_stream");

    let active = hub
        .active()
        .expect("CollabAttached must publish the bridge");
    assert_eq!(active.bridge_id, client.conn().bridge_id());
    (client, inbox, server_task)
}

async fn publish_clipboard_baseline(hub: &CollabHub, companion: &CollabClient, revision: u64) {
    companion
        .conn()
        .send_control(CollabControl::ClipboardSnapshot {
            revision,
            formats: vec![Format::PlainUtf8],
            owned: false,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !hub.clipboard_ready() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("clipboard baseline reached the hub");
}

fn deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut state: u32 = (seed as u32).wrapping_mul(0x9E37_79B9) ^ 0xA5A5_5A5A;
    for chunk in out.chunks_mut(4) {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let bytes = state.to_le_bytes();
        for (dst, src) in chunk.iter_mut().zip(bytes.iter()) {
            *dst = *src;
        }
    }
    out
}

fn make_test_delayed_entry(generation: u64) -> Arc<DelayedEntry> {
    let permit = Arc::new(PeerPermit::companion_local());
    Arc::new(DelayedEntry::new(
        EntryRef {
            source: permit.peer,
            version: EntryVersion {
                instance: 1,
                generation,
            },
        },
        Instant::now() + ENTRY_TTL,
        permit,
    ))
}

fn sample_drag_selection() -> DragSelection {
    DragSelection {
        items: vec![DragFile {
            id: "item-1".into(),
            name: "hello.txt".into(),
            size: 128,
            tree_entries: None,
            preview: None,
        }],
    }
}

// ============================================================================
// Mock Companion Clipboard Backend (real local disk pinning via SelectionRoots)
// ============================================================================

struct MockDiskPinnedSelection {
    roots: Arc<SelectionRoots>,
}

impl PinnedFileSelection for MockDiskPinnedSelection {
    fn manifest(&self) -> ClipboardFuture<'_, FileSelectionManifest> {
        let roots = self.roots.clone();
        Box::pin(async move {
            let scanned =
                tokio::task::spawn_blocking(move || crate::clipboard_files::scan_selection(&roots))
                    .await
                    .map_err(|_| ClipboardError::SourceUnavailable)??;
            Ok(scanned.manifest().clone())
        })
    }

    fn open_stream(
        &self,
        index: u32,
        offset: u64,
    ) -> ClipboardFuture<'_, Box<dyn ClipboardLocalFileStream>> {
        let roots = self.roots.clone();
        Box::pin(async move {
            let file = tokio::task::spawn_blocking(move || {
                let scanned = crate::clipboard_files::scan_selection(&roots)?;
                let pinned = scanned.file(index)?;
                pinned.open_stream()
            })
            .await
            .map_err(|_| ClipboardError::SourceUnavailable)??;
            let size = file.size();
            if offset > size {
                return Err(ClipboardError::Protocol);
            }
            Ok(Box::new(MockLocalFileStream {
                file,
                pos: offset,
                size,
            }) as Box<dyn ClipboardLocalFileStream>)
        })
    }
}

struct MockLocalFileStream {
    file: crate::clipboard_files::PinnedFile,
    pos: u64,
    size: u64,
}

impl ClipboardLocalFileStream for MockLocalFileStream {
    fn size(&self) -> u64 {
        self.size
    }

    fn next_chunk(&mut self) -> ClipboardFuture<'_, Option<bytes::Bytes>> {
        Box::pin(async move {
            if self.pos >= self.size {
                return Ok(None);
            }
            let want = (self.size - self.pos).min(64 * 1024) as usize;
            let mut buf = vec![0u8; want];
            let n = self.file.read_at(self.pos, &mut buf)?;
            if n == 0 {
                return Err(ClipboardError::SourceUnavailable);
            }
            self.pos += n as u64;
            buf.truncate(n);
            Ok(Some(bytes::Bytes::from(buf)))
        })
    }
}

struct MockCompanionClipboardBackend {
    revision: Mutex<HostRevision>,
    payloads: Mutex<HashMap<Format, Vec<u8>>>,
    file_roots: Mutex<Vec<PathBuf>>,
    pause_pin: Mutex<Option<oneshot::Sender<CancellationToken>>>,
    installed: Mutex<Option<(u64, Vec<Format>, Arc<CompanionRemoteClipboardBridge>)>>,
    changes_tx: watch::Sender<Snapshot>,
}

impl MockCompanionClipboardBackend {
    fn new() -> (Arc<Self>, watch::Receiver<Snapshot>) {
        let initial = Snapshot {
            revision: HostRevision(0),
            formats: Vec::new(),
            owned: false,
        };
        let (changes_tx, changes_rx) = watch::channel(initial);
        (
            Arc::new(Self {
                revision: Mutex::new(HostRevision(0)),
                payloads: Mutex::new(HashMap::new()),
                file_roots: Mutex::new(Vec::new()),
                pause_pin: Mutex::new(None),
                installed: Mutex::new(None),
                changes_tx,
            }),
            changes_rx,
        )
    }

    fn set_local(
        &self,
        payloads: Vec<(Format, Vec<u8>)>,
        file_roots: Vec<PathBuf>,
    ) -> HostRevision {
        let mut rev = self.revision.lock().unwrap();
        rev.0 += 1;
        let current = *rev;
        drop(rev);

        let mut map = self.payloads.lock().unwrap();
        map.clear();
        let mut formats = Vec::new();
        for (fmt, data) in payloads {
            formats.push(fmt);
            map.insert(fmt, data);
        }
        drop(map);

        *self.file_roots.lock().unwrap() = file_roots.clone();
        if !file_roots.is_empty() && !formats.contains(&Format::FileSelection) {
            formats.push(Format::FileSelection);
        }
        let _ = self.changes_tx.send_replace(Snapshot {
            revision: current,
            formats,
            owned: false,
        });
        current
    }

    fn installed(&self) -> Option<(u64, Vec<Format>, Arc<CompanionRemoteClipboardBridge>)> {
        self.installed.lock().unwrap().clone()
    }
}

impl CompanionClipboardBackend for MockCompanionClipboardBackend {
    fn read_if_current(
        &self,
        revision: HostRevision,
        format: Format,
    ) -> ClipboardFuture<'_, Vec<u8>> {
        let current = *self.revision.lock().unwrap();
        let data = self.payloads.lock().unwrap().get(&format).cloned();
        Box::pin(async move {
            if current != revision {
                return Err(ClipboardError::SnapshotChanged);
            }
            data.ok_or(ClipboardError::Gone)
        })
    }

    fn pin_file_selection(
        &self,
        revision: HostRevision,
    ) -> ClipboardFuture<'_, Arc<dyn PinnedFileSelection>> {
        let current = *self.revision.lock().unwrap();
        let roots = self.file_roots.lock().unwrap().clone();
        Box::pin(async move {
            if current != revision {
                return Err(ClipboardError::SnapshotChanged);
            }
            let pinned = tokio::task::spawn_blocking(move || SelectionRoots::pin(roots))
                .await
                .map_err(|_| ClipboardError::SourceUnavailable)??;
            let pause = self.pause_pin.lock().unwrap().take();
            if let Some(started) = pause {
                let dropped = CancellationToken::new();
                let _guard = dropped.clone().drop_guard();
                started.send(dropped).unwrap();
                std::future::pending::<()>().await;
            }
            Ok(Arc::new(MockDiskPinnedSelection {
                roots: Arc::new(pinned),
            }) as Arc<dyn PinnedFileSelection>)
        })
    }

    fn install_remote_delayed(
        self: Arc<Self>,
        entry_id: u64,
        _expected_revision: HostRevision,
        formats: Vec<Format>,
        bridge: Arc<CompanionRemoteClipboardBridge>,
    ) -> ClipboardFuture<'static, ()> {
        *self.installed.lock().unwrap() = Some((entry_id, formats, bridge));
        Box::pin(async move { Ok(()) })
    }

    fn clear_retired(&self) {
        *self.installed.lock().unwrap() = None;
    }
}

// ============================================================================
// Mock Companion Drag Backend
// ============================================================================

struct MockCompanionIncoming {
    activated: Arc<AtomicBool>,
    release_tx: Mutex<Option<oneshot::Sender<Point>>>,
    release_pending: Arc<AtomicBool>,
}

impl IncomingDrag for MockCompanionIncoming {
    fn activate(&mut self) -> Result<(), ClientError> {
        self.activated.store(true, Ordering::Release);
        Ok(())
    }

    fn release(&self, point: Point, focus: &FocusStop) {
        let _ = focus.while_active(|| {
            self.release_pending.store(true, Ordering::Release);
            if let Some(tx) = self.release_tx.lock().unwrap().take() {
                let _ = tx.send(point);
            }
        });
    }

    fn release_pending(&self) -> bool {
        self.release_pending.load(Ordering::Acquire)
    }
}

struct MockCompanionDragBackend {
    armed_edges: Mutex<Vec<(Point, Point)>>,
    cleared_count: AtomicUsize,
    prepared_count: AtomicUsize,
    activated: Arc<AtomicBool>,
    save_dir: PathBuf,
    save_done_tx: Mutex<Option<oneshot::Sender<Result<(), String>>>>,
    auto_save_on_release: AtomicBool,
    default_desktop: AtomicBool,
}

impl MockCompanionDragBackend {
    fn new(save_dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            armed_edges: Mutex::new(Vec::new()),
            cleared_count: AtomicUsize::new(0),
            prepared_count: AtomicUsize::new(0),
            activated: Arc::new(AtomicBool::new(false)),
            save_dir,
            save_done_tx: Mutex::new(None),
            auto_save_on_release: AtomicBool::new(true),
            default_desktop: AtomicBool::new(true),
        })
    }
}

impl CompanionDragBackend for MockCompanionDragBackend {
    fn input_desktop_active(&self) -> bool {
        self.default_desktop.load(Ordering::Acquire)
    }

    fn arm_drag_edge(&self, cursor: Point, delta: Point) {
        self.armed_edges.lock().unwrap().push((cursor, delta));
    }

    fn clear_drag_edge(&self) {
        self.cleared_count.fetch_add(1, Ordering::AcqRel);
    }

    fn prepare_drop(
        &self,
        _selection: DragSelection,
        focus: CancellationToken,
        callbacks: DropCallbacks,
    ) -> PrepareDrop {
        self.prepared_count.fetch_add(1, Ordering::AcqRel);
        let activated = self.activated.clone();
        let save_dir = self.save_dir.clone();
        let auto_save = self.auto_save_on_release.load(Ordering::Acquire);
        let save_done_tx = self.save_done_tx.lock().unwrap().take();
        Box::pin(async move {
            let (release_tx, release_rx) = oneshot::channel();
            let release_pending = Arc::new(AtomicBool::new(false));
            let pending_clone = release_pending.clone();
            tokio::spawn(async move {
                let DropCallbacks { save, discard, .. } = callbacks;
                tokio::select! {
                    biased;
                    _ = focus.cancelled() => {
                        pending_clone.store(false, Ordering::Release);
                        discard();
                    }
                    res = release_rx => {
                        if res.is_ok() && auto_save {
                            let outcome = match save(save_dir) {
                                Ok(rx) => rx.await.unwrap_or_else(|_| Err("save rx closed".into())),
                                Err(err) => Err(err.to_string()),
                            };
                            pending_clone.store(false, Ordering::Release);
                            if let Some(tx) = save_done_tx {
                                let _ = tx.send(outcome);
                            }
                        } else {
                            pending_clone.store(false, Ordering::Release);
                            discard();
                        }
                    }
                }
            });
            Ok(Box::new(MockCompanionIncoming {
                activated,
                release_tx: Mutex::new(Some(release_tx)),
                release_pending,
            }) as Box<dyn IncomingDrag>)
        })
    }
}

// ============================================================================
// Test 1: No-Companion Explicit Decline (Clipboard & Drag)
// ============================================================================

#[tokio::test]
async fn no_companion_explicit_decline_clipboard_and_drag() {
    let hub = Arc::new(CollabHub::new());
    let (render_tx, _render_rx) = mpsc::channel(8);
    let wake = Arc::new(Notify::new());
    let (clip_host, mut changes) =
        ServiceClipboardHost::new(hub.clone(), render_tx, wake, Arc::new(|_| {}));
    let detach_fired = Arc::new(AtomicUsize::new(0));
    let detach_counter = detach_fired.clone();
    clip_host.set_on_detach(Arc::new(move || {
        detach_counter.fetch_add(1, Ordering::AcqRel);
    }));
    hub.register_handler(clip_host.clone());

    let drag_host = CompanionDesktopDragHost::new(hub.clone());
    let tmp_dir = std::env::temp_dir().join(format!(
        "miocube-collab-test-decline-{}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&tmp_dir);
    let desktop_input = NativeDesktopInput::open(tmp_dir.join("desktop-input.json")).unwrap();
    let drag_adapter = DragHostAttachAdapter::new(drag_host.clone(), desktop_input.clone());
    hub.register_handler(drag_adapter);

    // 1. Detached ClipboardHost immediately declines with ClipboardError::Unavailable.
    assert!(!clip_host.is_available());
    assert!(!clip_host.capability().read);
    assert!(!clip_host.capability().write);
    assert!(clip_host.unavailable_reason().is_some());

    let read_err = clip_host
        .read_if_current(SourceRead {
            revision: HostRevision(1),
            format: Format::PlainUtf8,
            permit: Arc::new(PeerPermit::companion_local()),
            cancel: CancellationToken::new(),
        })
        .await
        .expect_err("detached read_if_current must fail");
    assert_eq!(read_err, ClipboardError::Unavailable);

    let pin_err = clip_host
        .pin_file_selection(HostRevision(1))
        .await
        .err()
        .expect("detached pin_file_selection must fail");
    assert_eq!(pin_err, ClipboardError::Unavailable);

    let install_err = clip_host
        .install_delayed(
            make_test_delayed_entry(1),
            HostRevision(0),
            vec![Format::PlainUtf8],
        )
        .await
        .expect_err("detached install_delayed must fail");
    assert_eq!(install_err, ClipboardError::Unavailable);

    // 2. Detached DragHost clears desktop_input drag_host and declines prepare_drop explicitly.
    assert!(!desktop_input.has_drag_host());
    let discarded = Arc::new(AtomicBool::new(false));
    let discarded_flag = discarded.clone();
    let err = drag_host
        .prepare_drop(
            sample_drag_selection(),
            CancellationToken::new(),
            DropCallbacks {
                #[cfg(windows)]
                claim: Box::new(|| CancellationToken::new().drop_guard()),
                save: Box::new(|_| Err("should not be called".into())),
                discard: Box::new(move || {
                    discarded_flag.store(true, Ordering::Release);
                }),
            },
        )
        .await
        .err()
        .expect("detached prepare_drop must decline");
    assert_eq!(err.to_string(), FILE_DRAG_UNAVAILABLE_ERROR);
    assert!(
        discarded.load(Ordering::Acquire),
        "callbacks.discard() must be called on explicit decline"
    );

    // 3. Attach then detach -> desktop_input drag_host toggles Some -> None and on_detach runs.
    let cancel = CancellationToken::new();
    let (client, _inbox, server_task) = connect_collab_pair(hub.clone(), cancel.clone()).await;
    assert!(clip_host.is_attached());
    assert!(!clip_host.is_available());
    changes.borrow_and_update();
    client
        .conn()
        .send_control(CollabControl::ClipboardSnapshot {
            revision: 0,
            formats: vec![],
            owned: false,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), changes.changed())
        .await
        .expect("clipboard baseline must arrive")
        .unwrap();
    assert!(clip_host.is_available());
    assert!(clip_host.formats().contains(&Format::PlainUtf8));
    assert!(clip_host.observed().formats.is_empty());
    assert!(desktop_input.has_drag_host());

    cancel.cancel();
    client.close("test_detach").await;
    let _ = tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server task teardown within 2s");

    assert!(!clip_host.is_available());
    assert!(!desktop_input.has_drag_host());
    assert_eq!(detach_fired.load(Ordering::Acquire), 1);

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

// ============================================================================
// Test 2: Bridged Clipboard Text + >64 KiB PNG + 6 MiB Virtual File Stream
// ============================================================================

#[tokio::test]
async fn cancelling_delayed_install_retires_the_sent_entry_without_closing_conn3() {
    let hub = Arc::new(CollabHub::new());
    let (render_tx, _render_rx) = mpsc::channel(1);
    let (host, _) = ServiceClipboardHost::new(
        hub.clone(),
        render_tx,
        Arc::new(Notify::new()),
        Arc::new(|_| {}),
    );
    hub.register_handler(host.clone());
    let shutdown = CancellationToken::new();
    let (companion, mut messages, server) =
        connect_collab_pair(hub.clone(), shutdown.clone()).await;
    publish_clipboard_baseline(&hub, &companion, 0).await;
    let entry = make_test_delayed_entry(1);

    tokio::time::timeout(Duration::from_secs(2), async {
        let mut install = Box::pin(host.install_delayed(
            entry.clone(),
            host.observed().revision,
            vec![Format::PlainUtf8],
        ));
        let entry_id = tokio::select! {
            outcome = &mut install => panic!("install finished before a reply: {outcome:?}"),
            message = messages.recv() => {
                let Some(CollabControl::ClipboardInstallDelayedRequest { entry_id, .. }) = message
                else {
                    panic!("expected an install request, got {message:?}");
                };
                entry_id
            }
        };
        drop(install);
        assert!(entry.retired().is_cancelled());
        let Some(CollabControl::Extension {
            kind, payload_json, ..
        }) = messages.recv().await
        else {
            panic!("expected an entry retirement");
        };
        assert_eq!(kind, "clipboard_retire_entries");
        assert_eq!(
            serde_json::from_str::<Vec<u64>>(&payload_json).unwrap(),
            [entry_id]
        );
        assert!(companion.conn().is_open());
    })
    .await
    .expect("install cancellation must not wait for the in-flight RPC");

    host.close().await;
    shutdown.cancel();
    companion.close("test_complete").await;
    server.await.unwrap();
}

#[tokio::test]
async fn clipboard_reconnect_rejects_old_revisions_with_reused_wire_ids() {
    let hub = Arc::new(CollabHub::new());
    let (render_tx, _) = mpsc::channel(1);
    let (host, _) = ServiceClipboardHost::new(
        hub.clone(),
        render_tx,
        Arc::new(Notify::new()),
        Arc::new(|_| {}),
    );
    hub.register_handler(host.clone());
    let (old, mut old_inbox, old_server) =
        connect_collab_pair(hub.clone(), CancellationToken::new()).await;
    publish_clipboard_baseline(&hub, &old, 7).await;
    let old_revision = host.observed().revision;

    async fn install(
        host: &ServiceClipboardHost,
        companion: &CollabClient,
        inbox: &mut mpsc::Receiver<CollabControl>,
        entry: Arc<DelayedEntry>,
    ) -> u64 {
        let mut operation =
            host.install_delayed(entry, host.observed().revision, vec![Format::PlainUtf8]);
        let message = tokio::select! {
            outcome = &mut operation => panic!("install finished early: {outcome:?}"),
            message = inbox.recv() => message,
        };
        let Some(CollabControl::ClipboardInstallDelayedRequest {
            req_id,
            entry_id,
            expected_revision,
            ..
        }) = message
        else {
            panic!("expected clipboard install")
        };
        assert_eq!(expected_revision, 7);
        companion
            .conn()
            .send_control(CollabControl::ClipboardInstallDelayedResponse {
                req_id,
                result: Ok(()),
            })
            .await
            .unwrap();
        operation.await.unwrap();
        entry_id
    }

    tokio::time::timeout(Duration::from_secs(2), async {
        let old_entry = make_test_delayed_entry(1);
        let entry_id = install(&host, &old, &mut old_inbox, old_entry.clone()).await;
        let read = |revision| SourceRead {
            revision,
            format: Format::PlainUtf8,
            permit: Arc::new(PeerPermit::companion_local()),
            cancel: CancellationToken::new(),
        };
        let mut old_read = host.read_if_current(read(old_revision));
        tokio::select! {
            result = &mut old_read => panic!("read finished early: {result:?}"),
            message = old_inbox.recv() => assert!(matches!(
                message, Some(CollabControl::ClipboardReadRequest { revision: 7, .. })
            )),
        }
        assert!(hub.detach(old.conn().bridge_id(), "reconnect"));
        assert!(old_entry.retired().is_cancelled());
        assert!(!host.still_current(old_revision));
        assert!(old_read.await.is_err());

        let (new, mut new_inbox, new_server) =
            connect_collab_pair(hub.clone(), CancellationToken::new()).await;
        publish_clipboard_baseline(&hub, &new, 7).await;
        assert!(new.conn().bridge_id() > old.conn().bridge_id());
        assert_ne!(old_revision, host.observed().revision);
        assert_eq!(
            host.read_if_current(read(old_revision)).await,
            Err(ClipboardError::SnapshotChanged),
        );
        let new_entry = make_test_delayed_entry(1);
        assert_eq!(
            install(&host, &new, &mut new_inbox, new_entry.clone()).await,
            entry_id
        );
        assert!(!hub.detach(old.conn().bridge_id(), "late old teardown"));
        assert!(!new_entry.retired().is_cancelled());
        assert!(host.still_current(host.observed().revision));
        new.close("done").await;
        new_server.await.unwrap();
        old.close("done").await;
        old_server.await.unwrap();
    })
    .await
    .expect("clipboard generation isolation");
}

#[tokio::test]
async fn bridged_clipboard_text_and_virtual_file_stream_roundtrip() {
    let hub = Arc::new(CollabHub::new());
    let (render_tx, mut render_rx) = mpsc::channel::<RenderRequest>(16);
    let wake = Arc::new(Notify::new());
    let rendered_outcomes = Arc::new(Mutex::new(Vec::<bool>::new()));
    let outcomes_cb = rendered_outcomes.clone();
    let (clip_host, mut changes_rx) = ServiceClipboardHost::new(
        hub.clone(),
        render_tx,
        wake.clone(),
        Arc::new(move |res| {
            outcomes_cb.lock().unwrap().push(res.is_ok());
        }),
    );
    hub.register_handler(clip_host.clone());

    let cancel = CancellationToken::new();
    let (client, mut client_inbox, server_task) =
        connect_collab_pair(hub.clone(), cancel.clone()).await;

    let (backend, backend_changes) = MockCompanionClipboardBackend::new();
    let runner = CompanionClipboardRunner::new(client.conn().clone(), backend.clone());
    let forwarder = runner.spawn_snapshot_forwarder(backend_changes);
    let runner_loop = {
        let runner = runner.clone();
        tokio::spawn(async move {
            while let Some(msg) = client_inbox.recv().await {
                let _ = runner.handle_control(msg).await;
            }
        })
    };

    // ── Part A: Companion -> Service (inline UTF-8 + >64 KiB PNG + local pinned disk file) ──
    let tmp_dir =
        std::env::temp_dir().join(format!("miocube-collab-clip-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let local_file_path = tmp_dir.join("local-doc.bin");
    let local_file_bytes = deterministic_bytes(300 * 1024, 0x33);
    std::fs::write(&local_file_path, &local_file_bytes).unwrap();

    let inline_text = b"hello miocube collab clipboard!".to_vec();
    let large_png = deterministic_bytes(192 * 1024, 0x77); // > 64 KiB -> ClipboardChunk stream

    backend.set_local(
        vec![
            (Format::PlainUtf8, inline_text.clone()),
            (Format::ImagePng, large_png.clone()),
        ],
        vec![local_file_path.clone()],
    );

    // Wait for snapshot to propagate to ServiceClipboardHost.
    let rev = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let snapshot = clip_host.observed();
            if snapshot.formats.contains(&Format::FileSelection) {
                break snapshot.revision;
            }
            changes_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("snapshot propagated");
    assert!(clip_host.still_current(rev));

    let permit = Arc::new(PeerPermit::companion_local());
    let got_text = clip_host
        .read_if_current(SourceRead {
            revision: rev,
            format: Format::PlainUtf8,
            permit: permit.clone(),
            cancel: CancellationToken::new(),
        })
        .await
        .expect("inline UTF-8 read");
    assert_eq!(got_text, inline_text);

    let got_png = clip_host
        .read_if_current(SourceRead {
            revision: rev,
            format: Format::ImagePng,
            permit: permit.clone(),
            cancel: CancellationToken::new(),
        })
        .await
        .expect("chunked PNG read (>64 KiB)");
    assert_eq!(got_png, large_png);

    // Cancel after root capture, before scan completion. More than two
    // windows of replacements must not consume any of the eight pin slots.
    tokio::time::timeout(Duration::from_secs(10), async {
        for _ in 0..20 {
            let (started, scan) = oneshot::channel();
            *backend.pause_pin.lock().unwrap() = Some(started);
            let dropped = {
                let pin = clip_host.pin_file_selection(rev);
                tokio::select! {
                    result = pin => panic!("pin finished before cancellation: {:?}", result.err()),
                    dropped = scan => dropped.unwrap(),
                }
            };
            dropped.cancelled().await;
        }
    })
    .await
    .expect("cancel each provisional pin on the live attachment");
    let mut adopted = Vec::new();
    for _ in 0..7 {
        adopted.push(clip_host.pin_file_selection(rev).await.unwrap());
    }
    let pinned = clip_host
        .pin_file_selection(rev)
        .await
        .expect("pin local file selection");
    drop(adopted);
    let manifest = pinned.manifest().await.expect("pinned manifest");
    assert_eq!(manifest.entries.len(), 1);
    assert_eq!(manifest.entries[0].size, local_file_bytes.len() as u64);

    let mut local_stream = pinned.open_stream(0, 0).await.expect("open pinned stream");
    assert_eq!(local_stream.size(), local_file_bytes.len() as u64);
    let mut streamed = Vec::with_capacity(local_file_bytes.len());
    while let Some(chunk) = local_stream.next_chunk().await.expect("pinned chunk") {
        streamed.extend_from_slice(&chunk);
    }
    assert_eq!(streamed, local_file_bytes);

    // ── Part B: Service -> Companion (delayed inline + >64 KiB PNG + 6 MiB virtual file) ──
    let remote_text = b"remote peer text payload".to_vec();
    let remote_png = deterministic_bytes(220 * 1024, 0x99); // > 64 KiB
    let vfile_size: usize = 6 * 1024 * 1024; // 6 MiB virtual file
    let vfile_bytes = Arc::new(deterministic_bytes(vfile_size, 0x55));
    let remote_manifest = FileSelectionManifest {
        entries: vec![
            FileSelectionEntry {
                path: "archive.bin".into(),
                directory: false,
                size: vfile_size as u64,
            },
            FileSelectionEntry {
                path: "empty.bin".into(),
                directory: false,
                size: 0,
            },
        ],
    };
    let remote_manifest_wire = remote_manifest.to_wire().unwrap();
    let (provider_verified, mut file_verified) = tokio::sync::mpsc::unbounded_channel();

    // Spawn a simulated remote clipboard provider servicing `render_rx`.
    let provider_vfile = vfile_bytes.clone();
    let provider_text = remote_text.clone();
    let provider_png = remote_png.clone();
    let provider_cancel = cancel.clone();
    let render_provider = tokio::spawn(async move {
        loop {
            let req = tokio::select! {
                biased;
                _ = provider_cancel.cancelled() => break,
                req = render_rx.recv() => match req {
                    Some(req) => req,
                    None => break,
                },
            };
            match req {
                RenderRequest::Format { format, reply, .. } => {
                    let data = match format {
                        Format::PlainUtf8 => provider_text.clone(),
                        Format::ImagePng => provider_png.clone(),
                        Format::FileSelection => remote_manifest_wire.clone(),
                        Format::HtmlFragment => b"<p>hi</p>".to_vec(),
                    };
                    let _ = reply.send(Ok(data));
                }
                RenderRequest::CheckSelection { reply, .. } => {
                    let _ = reply.send(Ok(()));
                }
                RenderRequest::BeginPaste {
                    entry,
                    lease,
                    reply,
                } => {
                    lease.commit("lease-1".into(), None);
                    entry.set_paste(lease);
                    let _ = reply.send(Ok(()));
                }
                RenderRequest::FileStream {
                    expected_size,
                    chunks,
                    cancel: stream_cancel,
                    verified,
                    index,
                    ..
                } => {
                    assert_eq!(
                        expected_size,
                        if index == 0 {
                            provider_vfile.len() as u64
                        } else {
                            0
                        }
                    );
                    let bytes = provider_vfile.clone();
                    let file_verified = provider_verified.clone();
                    tokio::spawn(async move {
                        let mut pos = 0usize;
                        while pos < expected_size as usize {
                            if stream_cancel.is_cancelled() {
                                return;
                            }
                            let end = (pos + 256 * 1024).min(bytes.len());
                            if chunks
                                .send(FileChunk::Data(bytes[pos..end].to_vec()))
                                .await
                                .is_err()
                            {
                                return;
                            }
                            pos = end;
                        }
                        if chunks.send(FileChunk::Eof).await.is_ok() {
                            let _ = file_verified.send((index, verified.await.is_ok()));
                        }
                    });
                }
            }
        }
    });

    clip_host
        .install_delayed(
            make_test_delayed_entry(10),
            rev,
            vec![Format::PlainUtf8, Format::ImagePng, Format::FileSelection],
        )
        .await
        .expect("install_delayed");

    let (entry_id, installed_formats, remote_bridge) = backend
        .installed()
        .expect("Companion received install_remote_delayed");
    assert_eq!(
        installed_formats,
        vec![Format::PlainUtf8, Format::ImagePng, Format::FileSelection]
    );

    tokio::time::timeout(Duration::from_secs(2), wake.notified())
        .await
        .expect("attachment refresh");
    // Inline text + chunked >64 KiB PNG render from Service -> Companion.
    let rendered_text = remote_bridge
        .render_format(entry_id, Format::PlainUtf8)
        .await
        .expect("render inline text");
    assert_eq!(rendered_text, remote_text);

    let rendered_png = remote_bridge
        .render_format(entry_id, Format::ImagePng)
        .await
        .expect("render chunked >64 KiB PNG");
    assert_eq!(rendered_png, remote_png);

    remote_bridge
        .check_selection(entry_id)
        .await
        .expect("check_selection");

    let lease = remote_bridge
        .begin_paste(entry_id, Format::FileSelection)
        .await
        .expect("begin_paste");
    let mut stream = lease.open_file(0).await.expect("open leased file");
    let mut sequential = Vec::new();
    while let Some(chunk) = stream.next_chunk().await.expect("sequential paste stream") {
        sequential.extend(chunk);
    }
    assert_eq!(sequential, *vfile_bytes);
    // A second file can finish while Explorer still owns the first verdict.
    let mut empty = lease.open_file(1).await.unwrap();
    assert!(empty.next_chunk().await.unwrap().is_none());
    assert!(file_verified.try_recv().is_err());
    empty.complete(Ok(()));
    async fn next_verdict(rx: &mut mpsc::UnboundedReceiver<(u32, bool)>) -> Option<(u32, bool)> {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("provider verdict")
    }
    assert_eq!(next_verdict(&mut file_verified).await, Some((1, true)));
    let stale = stream.stream_id();
    stream.complete(Err(ClipboardError::Write));
    assert_eq!(next_verdict(&mut file_verified).await, Some((0, false)));
    let mut reopened = lease.open_file(0).await.unwrap();
    while reopened.next_chunk().await.unwrap().is_some() {}
    client
        .conn()
        .send_control(CollabControl::ClipboardVirtualFileResult {
            lease_id: lease.lease_id(),
            stream_id: stale,
            result: Ok(()),
        })
        .await
        .unwrap();
    // A negative verdict after the stale positive makes correlation
    // observable regardless of when the service processes its queue.
    reopened.complete(Err(ClipboardError::Read));
    assert_eq!(next_verdict(&mut file_verified).await, Some((0, false)));
    let mut full = remote_bridge.open_virtual_file(&lease, 0, 0).await.unwrap();
    assert_eq!(full.read_all().await.unwrap(), *vfile_bytes);
    assert_eq!(next_verdict(&mut file_verified).await, Some((0, true)));
    let mut direct = remote_bridge.open_virtual_file(&lease, 1, 0).await.unwrap();
    assert_eq!(direct.read(&mut [0]).await.unwrap(), 0);
    assert_eq!(next_verdict(&mut file_verified).await, Some((1, true)));
    let mut abandoned = lease.open_file(1).await.unwrap();
    assert!(abandoned.next_chunk().await.unwrap().is_none());
    drop(abandoned);
    assert_eq!(next_verdict(&mut file_verified).await, Some((1, false)));
    drop(lease);
    use futures_util::FutureExt;
    assert!(
        wake.notified().now_or_never().is_none(),
        "render traffic must not wake peer refresh"
    );
    cancel.cancel();
    client.close("test_done").await;
    let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
    forwarder.abort();
    runner_loop.abort();
    render_provider.abort();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

// ============================================================================
// Test 3: Bridged FileDrag Outgoing & Incoming Roundtrip + Detach Cleanup
// ============================================================================

#[tokio::test]
async fn bridged_file_drag_outgoing_and_incoming_roundtrip() {
    let hub = Arc::new(CollabHub::new());
    let drag_host = CompanionDesktopDragHost::new(hub.clone());
    let outgoing_capture = Arc::new(CaptureQueue::default());
    drag_host.set_outgoing_capture(outgoing_capture.clone());

    let tmp_dir =
        std::env::temp_dir().join(format!("miocube-collab-drag-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp_dir);
    let desktop_input = NativeDesktopInput::open(tmp_dir.join("desktop-input.json")).unwrap();
    let adapter = DragHostAttachAdapter::new(drag_host.clone(), desktop_input.clone());
    hub.register_handler(adapter);

    let cancel = CancellationToken::new();
    let (client, mut client_inbox, server_task) =
        connect_collab_pair(hub.clone(), cancel.clone()).await;

    let drop_dest = tmp_dir.join("DroppedHere");
    let drag_backend = MockCompanionDragBackend::new(drop_dest.clone());
    let drag_runner = CompanionDragRunner::new(client.conn().clone(), drag_backend.clone());
    let runner_loop = {
        let runner = drag_runner.clone();
        tokio::spawn(async move {
            while let Some(msg) = client_inbox.recv().await {
                let _ = runner.handle_control(msg).await;
            }
        })
    };

    // ── Outgoing FileDrag (Companion -> Service) ──
    let cursor = Point::new(1919, 540);
    let delta = Point::new(8, 0);
    drag_host.arm_drag_edge(cursor, delta);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if !drag_backend.armed_edges.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("arm_drag_edge delivered to Companion");
    assert_eq!(drag_backend.armed_edges.lock().unwrap()[0], (cursor, delta));

    let companion_live = CancellationToken::new();
    let dragged_paths = vec![PathBuf::from(r"C:\Users\alice\Desktop\report.pdf")];
    drag_runner
        .emit_edge_entered(cursor, delta, dragged_paths.clone(), companion_live.clone())
        .await
        .expect("emit_edge_entered");

    let captured = tokio::time::timeout(Duration::from_secs(2), outgoing_capture.recv())
        .await
        .expect("Service received Capture::FileDrag");
    let service_live = match captured {
        Capture::FileDrag {
            cursor: got_cursor,
            delta: got_delta,
            source: FileDragSource::LocalPaths(got_paths),
            live,
        } => {
            assert_eq!(got_cursor, cursor);
            assert_eq!(got_delta, delta);
            assert_eq!(got_paths, dragged_paths);
            live
        }
        _ => panic!("expected Capture::FileDrag with FileDragSource::LocalPaths"),
    };
    assert!(!service_live.is_cancelled());
    companion_live.cancel();
    tokio::time::timeout(Duration::from_secs(2), service_live.cancelled())
        .await
        .expect("DragEdgeCancelled propagated to Service live token");

    drag_host.clear_drag_edge();
    tokio::time::timeout(Duration::from_secs(2), async {
        while drag_backend.cleared_count.load(Ordering::Acquire) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("clear_drag_edge delivered to Companion");

    // ── Incoming FileDrag (Service -> Companion) with Save Roundtrip ──
    let (save_done_tx, save_done_rx) = oneshot::channel();
    *drag_backend.save_done_tx.lock().unwrap() = Some(save_done_tx);
    let (finish_save, held_save) = oneshot::channel();
    let (save_started, saving) = oneshot::channel();

    let saved_dir = Arc::new(Mutex::new(None::<PathBuf>));
    let saved_dir_cb = saved_dir.clone();
    let discarded = Arc::new(AtomicBool::new(false));
    let discarded_cb = discarded.clone();
    let focus_token = CancellationToken::new();
    let mut incoming = drag_host
        .prepare_drop(
            sample_drag_selection(),
            focus_token,
            DropCallbacks {
                #[cfg(windows)]
                claim: Box::new(|| CancellationToken::new().drop_guard()),
                save: Box::new(move |dir| {
                    *saved_dir_cb.lock().unwrap() = Some(dir);
                    let _ = save_started.send(());
                    Ok(held_save)
                }),
                discard: Box::new(move || {
                    discarded_cb.store(true, Ordering::Release);
                }),
            },
        )
        .await
        .expect("prepare_drop succeeded");

    incoming.activate().expect("activate succeeded");
    tokio::time::timeout(Duration::from_secs(2), async {
        while !drag_backend.activated.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("Companion IncomingDrag activated");

    let focus_stop = FocusStop::new_for_agent();
    incoming.release(Point::new(400, 300), &focus_stop);
    assert!(incoming.release_pending());
    tokio::time::timeout(Duration::from_secs(2), saving)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !incoming.release_pending(),
        "pointer fence must clear while Files is still saving"
    );
    // The NativeDesktopInput motion loop drops this handle after release
    // resolution; doing so must not discard the still-running save.
    drop(incoming);
    finish_save.send(Ok(())).unwrap();

    let save_outcome = tokio::time::timeout(Duration::from_secs(2), save_done_rx)
        .await
        .expect("save completed")
        .unwrap();
    assert_eq!(save_outcome, Ok(()));
    assert_eq!(saved_dir.lock().unwrap().clone(), Some(drop_dest));
    assert!(
        !discarded.load(Ordering::Acquire),
        "accepted drop must NOT invoke discard"
    );

    // ── In-Flight Drop on Abrupt CollabDetach invokes discard() & clears drag_host ──
    drag_backend
        .auto_save_on_release
        .store(false, Ordering::Release);
    let inflight_discarded = Arc::new(AtomicBool::new(false));
    let inflight_discard_cb = inflight_discarded.clone();
    drag_backend.activated.store(false, Ordering::Release);
    let incoming_gesture = CancellationToken::new();
    let mut inflight = drag_host
        .prepare_drop(
            sample_drag_selection(),
            incoming_gesture.clone(),
            DropCallbacks {
                #[cfg(windows)]
                claim: Box::new(|| CancellationToken::new().drop_guard()),
                save: Box::new(|_| Err("unexpected save".into())),
                discard: Box::new(move || {
                    inflight_discard_cb.store(true, Ordering::Release);
                }),
            },
        )
        .await
        .expect("second prepare_drop");

    inflight.activate().expect("second activate_drop");
    drag_runner
        .emit_edge_entered(cursor, delta, dragged_paths, CancellationToken::new())
        .await
        .unwrap();
    let Capture::FileDrag {
        live: outgoing_gesture,
        ..
    } = tokio::time::timeout(Duration::from_secs(2), outgoing_capture.recv())
        .await
        .unwrap()
    else {
        panic!("expected outgoing drag")
    };
    assert!(!outgoing_gesture.is_cancelled());
    assert!(!incoming_gesture.is_cancelled());
    tokio::time::timeout(Duration::from_secs(2), async {
        while !drag_backend.activated.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("second drag activated before detach");
    assert!(hub.detach(client.conn().bridge_id(), "test_detach"));
    assert!(incoming_gesture.is_cancelled());
    assert!(outgoing_gesture.is_cancelled());

    cancel.cancel();
    client.close("test_detach").await;
    let _ = tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server teardown within 2s");

    assert!(
        !desktop_input.has_drag_host(),
        "CollabDetach must immediately clear desktop_input drag_host"
    );
    assert!(
        inflight_discarded.load(Ordering::Acquire),
        "CollabDetach must invoke callbacks.discard() on unclaimed in-flight drops"
    );

    runner_loop.abort();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn companion_drag_accepts_more_files_than_the_concurrent_rpc_limit() {
    let hub = Arc::new(CollabHub::new());
    let host = CompanionDesktopDragHost::new(hub.clone());
    let captures = Arc::new(CaptureQueue::default());
    host.set_outgoing_capture(captures.clone());
    hub.register_handler(host);
    let (client, _inbox, server) = connect_collab_pair(hub, CancellationToken::new()).await;
    let dir = tempfile::tempdir().unwrap();
    let count = super::collab_proto::COLLAB_MAX_INFLIGHT_RPCS + 1;
    let paths = (0..count)
        .map(|index| {
            let path = dir.path().join(format!("{index}.txt"));
            std::fs::write(&path, b"hello").unwrap();
            path
        })
        .collect();
    let runner = CompanionDragRunner::new(
        client.conn().clone(),
        MockCompanionDragBackend::new(dir.path().into()),
    );
    let live = CancellationToken::new();
    runner
        .emit_stream_selection(Point::new(10, 10), Point::new(1, 0), paths, live.clone())
        .await
        .expect("65 valid files fit the drag metadata budget");
    let capture = tokio::time::timeout(Duration::from_secs(2), captures.recv())
        .await
        .unwrap();
    let Capture::FileDrag {
        source: FileDragSource::Companion(selection),
        ..
    } = capture
    else {
        panic!("expected a streamed drag selection");
    };
    assert_eq!(selection.descriptor.items.len(), count);
    drop(selection);
    live.cancel();
    client.close("done").await;
    server.await.unwrap();
}

#[tokio::test]
async fn dropped_groups_report_a_broken_middle_root_and_save_both_siblings()
-> Result<(), ClientError> {
    use crate::{
        file_transfer::{FileError, FileState},
        native_file_transfer::{FileShareItemOutcome, OwnedFileSelection},
    };

    let dir = tempfile::tempdir()?;
    let (_relay, sender, receiver) = admitted_file_peers(dir.path()).await?;
    let inbox = dir.path().join("inbox");
    receiver
        .set_local_service_peer_rule(Service::Files, sender.status().await.node.node_id, true)
        .await?;
    receiver.enable_files(&inbox).await?;
    sender.sync_services(receiver.address()).await?;

    let hub = Arc::new(CollabHub::new());
    let host = CompanionDesktopDragHost::new(hub.clone());
    let captures = Arc::new(CaptureQueue::default());
    host.set_outgoing_capture(captures.clone());
    hub.register_handler(host);
    let cancel = CancellationToken::new();
    let (client, mut inbox_rx, server) = connect_collab_pair(hub, cancel.clone()).await;
    let runner = CompanionDragRunner::new(
        client.conn().clone(),
        MockCompanionDragBackend::new(dir.path().into()),
    );
    let dispatch = {
        let runner = runner.clone();
        tokio::spawn(async move {
            while let Some(control) = inbox_rx.recv().await {
                runner.handle_control(control).await;
            }
        })
    };

    let first = dir.path().join("first.txt");
    let broken = dir.path().join("broken");
    let last = dir.path().join("last.txt");
    std::fs::create_dir(&broken)?;
    std::fs::write(&first, b"first body")?;
    std::fs::write(&last, b"last body")?;
    for origin in ["local", "companion"] {
        let child = broken.join("removed-after-selection");
        std::fs::write(&child, b"selected body")?;
        let paths = vec![first.clone(), broken.clone(), last.clone()];
        let files = if origin == "local" {
            OwnedFileSelection::open(paths).await?
        } else {
            runner
                .emit_stream_selection(
                    Point::new(10, 10),
                    Point::new(1, 0),
                    paths,
                    cancel.child_token(),
                )
                .await?;
            let Capture::FileDrag {
                source: FileDragSource::Companion(file),
                ..
            } = tokio::time::timeout(Duration::from_secs(2), captures.recv()).await?
            else {
                panic!("expected a streamed selection")
            };
            OwnedFileSelection::from_companion(file.descriptor, file.source)
        };
        let selection = files.drag_descriptor()?;
        std::fs::remove_file(child)?;
        let target = dir.path().join(origin);
        std::fs::create_dir(&target)?;
        crate::native_desktop_input::assert_failed_drop_roundtrip(
            &sender,
            &receiver,
            files,
            target.clone(),
        )
        .await?;
        let group = sender
            .file_shares()
            .into_iter()
            .find(|group| group.items[0].task_id == selection.id())
            .expect("Files retains the dropped group");
        assert_eq!(group.items.len(), 3);
        for (index, item) in group.items.iter().enumerate() {
            assert_eq!(item.task_id, selection.items[index].id);
            let FileShareItemOutcome::Task { status } = &item.outcome else {
                panic!("each root must have its own task");
            };
            if index == 1 {
                assert_eq!(status.state, FileState::Failed);
                assert_eq!(status.error, Some(FileError::SourceFailed));
            } else {
                assert_eq!(status.state, FileState::Complete);
                assert!(status.receipt.is_some());
            }
        }
        assert_eq!(std::fs::read(target.join("first.txt"))?, b"first body");
        assert_eq!(std::fs::read(target.join("last.txt"))?, b"last body");
        assert!(!target.join("broken").exists());
    }
    assert_eq!(std::fs::read_dir(inbox)?.count(), 0);
    client.close("done").await;
    cancel.cancel();
    server.await?;
    dispatch.await?;
    receiver.close().await?;
    sender.close().await?;
    Ok(())
}

#[tokio::test]
async fn companion_declines_and_cancels_uncommitted_drags_off_default_desktop() {
    let hub = Arc::new(CollabHub::new());
    let host = CompanionDesktopDragHost::new(hub.clone());
    hub.register_handler(host.clone());
    let (client, mut inbox, server) = connect_collab_pair(hub, CancellationToken::new()).await;
    let backend = MockCompanionDragBackend::new(PathBuf::new());
    let runner = CompanionDragRunner::new(client.conn().clone(), backend.clone());
    let dispatch = tokio::spawn(async move {
        while let Some(control) = inbox.recv().await {
            runner.handle_control(control).await;
        }
    });
    let callbacks = || DropCallbacks {
        #[cfg(windows)]
        claim: Box::new(|| CancellationToken::new().drop_guard()),
        save: Box::new(|_| Err("unexpected save".into())),
        discard: Box::new(|| {}),
    };
    backend.default_desktop.store(false, Ordering::Release);
    let rejected = host
        .prepare_drop(
            sample_drag_selection(),
            CancellationToken::new(),
            callbacks(),
        )
        .await
        .err()
        .expect("secure desktop must reject preparation");
    assert!(rejected.to_string().contains("Default input desktop"));
    assert_eq!(backend.prepared_count.load(Ordering::Acquire), 0);

    backend.default_desktop.store(true, Ordering::Release);
    let gesture = CancellationToken::new();
    let mut prepared = host
        .prepare_drop(sample_drag_selection(), gesture.clone(), callbacks())
        .await
        .expect("Default desktop accepts preparation");
    backend.default_desktop.store(false, Ordering::Release);
    tokio::time::timeout(Duration::from_secs(2), gesture.cancelled())
        .await
        .expect("switch away must cancel a prepared drop before commit");
    assert!(prepared.activate().is_err());
    assert!(!backend.activated.load(Ordering::Acquire));
    client.close("done").await;
    server.await.unwrap();
    dispatch.await.unwrap();
}

// ============================================================================
// Test 4: Conn #3 Requires Matching Conn #1 + <= 2s Teardown (session_cancel
//         & Abrupt EOF) + Generation-Fenced Reattach
// ============================================================================

struct CountingSubsystem {
    attaches: Mutex<Vec<u64>>,
    detaches: Mutex<Vec<u64>>,
}

impl CountingSubsystem {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            attaches: Mutex::new(Vec::new()),
            detaches: Mutex::new(Vec::new()),
        })
    }
}

impl CollabSubsystemHandler for CountingSubsystem {
    fn capabilities(&self) -> &'static [&'static str] {
        &[CAP_CLIPBOARD_V1, super::collab_proto::CAP_NOTIFICATIONS_V1]
    }

    fn on_attach(&self, attachment: &CollabAttachment) {
        self.attaches.lock().unwrap().push(attachment.bridge_id);
    }

    fn on_detach(&self, bridge_id: u64, _reason: &str) {
        self.detaches.lock().unwrap().push(bridge_id);
    }

    fn handle_message(
        self: Arc<Self>,
        _bridge_id: u64,
        conn: &Arc<CollabConn>,
        message: &CollabControl,
    ) -> bool {
        if let CollabControl::ClipboardCheckSelectionRequest { req_id, .. } = message {
            let _ = conn.try_send_control(CollabControl::ClipboardCheckSelectionResponse {
                req_id: *req_id,
                result: Ok(()),
            });
            return true;
        }
        false
    }
}

#[tokio::test]
async fn conn3_requires_matching_conn1_and_tears_down_within_2s_with_reattach() {
    let shutdown = CancellationToken::new();
    let tmp_dir =
        std::env::temp_dir().join(format!("miocube-collab-hub-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp_dir);
    let config = ServiceConfig {
        service_name: "MioCubeCollabTest".into(),
        data_dir: tmp_dir.clone(),
        operator_sid: None,
    };
    let agent_hub = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::with_fn(|| {
        (CtrlAltDelOutcome::Unavailable, None)
    })));
    let user_hub = UserBridgeHub::with_service_node_host(
        config,
        agent_hub,
        LeaseRegistry::new(),
        ServiceLinkLog::Inactive,
        shutdown.clone(),
    );
    let collab_hub = user_hub.collab_hub().clone();
    let counting = CountingSubsystem::new();
    collab_hub.register_handler(counting.clone());

    let active_session = Arc::new(AtomicUsize::new(1));
    let get_session = {
        let active_session = active_session.clone();
        move || Some(active_session.load(Ordering::Acquire) as u32)
    };

    // 4a. Conn #3 BEFORE any Conn #1 MUST be rejected!
    {
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let session_cancel = CancellationToken::new();
        let hub = user_hub.clone();
        let sd = shutdown.clone();
        let gs = get_session.clone();
        let srv = tokio::spawn(async move {
            hub.serve_connection_with_handshake_permit(
                server_io,
                ValidatedPipeClient {
                    pid: 4242,
                    session_id: 1,
                },
                sd,
                session_cancel,
                gs,
                None,
            )
            .await;
        });
        let err = CollabClient::connect_stream(
            client_io,
            4242,
            1,
            vec![CAP_CLIPBOARD_V1.into()],
            CancellationToken::new(),
        )
        .await
        .err()
        .expect("Conn #3 without Conn #1 must fail");
        let _ = err;
        let _ = tokio::time::timeout(Duration::from_secs(2), srv).await;
        assert!(collab_hub.active().is_none());
    }

    // 4b. Attach Conn #1 (pid=4242, session_id=1), then test mismatched PID Conn #3 -> rejected!
    let session1_cancel = CancellationToken::new();
    let (conn1_server_io, conn1_client_io) = tokio::io::duplex(64 * 1024);
    let conn1_task = {
        let hub = user_hub.clone();
        let sd = shutdown.clone();
        let sc = session1_cancel.clone();
        let gs = get_session.clone();
        tokio::spawn(async move {
            hub.serve_connection_with_handshake_permit(
                conn1_server_io,
                ValidatedPipeClient {
                    pid: 4242,
                    session_id: 1,
                },
                sd,
                sc,
                gs,
                None,
            )
            .await;
        })
    };
    let conn1_client = UserControlClient::connect_stream(conn1_client_io, 4242, 1)
        .await
        .expect("Conn #1 UserCompanion connect");

    // Mismatched PID (9999 != 4242) -> rejected!
    {
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let hub = user_hub.clone();
        let sd = shutdown.clone();
        let sc = session1_cancel.clone();
        let gs = get_session.clone();
        let srv = tokio::spawn(async move {
            hub.serve_connection_with_handshake_permit(
                server_io,
                ValidatedPipeClient {
                    pid: 9999,
                    session_id: 1,
                },
                sd,
                sc,
                gs,
                None,
            )
            .await;
        });
        assert!(
            CollabClient::connect_stream(
                client_io,
                9999,
                1,
                vec![CAP_CLIPBOARD_V1.into()],
                CancellationToken::new(),
            )
            .await
            .is_err(),
            "Conn #3 with mismatched PID must be rejected"
        );
        let _ = tokio::time::timeout(Duration::from_secs(2), srv).await;
    }

    // 4c. Attach matching Conn #3 (pid=4242, session_id=1) -> succeeds!
    let (c3_server_io, c3_client_io) = tokio::io::duplex(64 * 1024);
    let c3_task = {
        let hub = user_hub.clone();
        let sd = shutdown.clone();
        let sc = session1_cancel.clone();
        let gs = get_session.clone();
        tokio::spawn(async move {
            hub.serve_connection_with_handshake_permit(
                c3_server_io,
                ValidatedPipeClient {
                    pid: 4242,
                    session_id: 1,
                },
                sd,
                sc,
                gs,
                None,
            )
            .await;
        })
    };
    let (c3_client, _c3_inbox) = CollabClient::connect_stream(
        c3_client_io,
        4242,
        1,
        vec![CAP_CLIPBOARD_V1.into()],
        CancellationToken::new(),
    )
    .await
    .expect("matching Conn #3 must attach");
    assert!(c3_client.conn().notification_lane().is_none());

    let reply = c3_client
        .conn()
        .call(
            |req_id| CollabControl::ClipboardCheckSelectionRequest {
                req_id,
                entry_id: 1,
            },
            Duration::from_secs(2),
        )
        .await
        .expect("Conn #3 RPC roundtrip");
    assert!(matches!(
        reply,
        CollabControl::ClipboardCheckSelectionResponse { result: Ok(()), .. }
    ));

    let bridge_id_1 = collab_hub.active().expect("active bridge 1").bridge_id;

    // 4d. Trigger `session_cancel` -> MUST tear down <= 2s!
    let t0 = Instant::now();
    session1_cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), c3_task)
        .await
        .expect("Conn #3 server task must finish within 2s on session_cancel")
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), conn1_task).await;
    drop(conn1_client);
    c3_client.close("session1_ended").await;
    assert!(t0.elapsed() <= Duration::from_secs(2));
    assert!(collab_hub.active().is_none());
    assert!(counting.detaches.lock().unwrap().contains(&bridge_id_1));

    // 4e. Fresh session 2 reattach (pid=5353, session_id=2) + generation fence check!
    active_session.store(2, Ordering::Release);
    let session2_cancel = CancellationToken::new();
    let (conn1_s2_srv, conn1_s2_cli) = tokio::io::duplex(64 * 1024);
    let conn1_s2_task = {
        let hub = user_hub.clone();
        let sd = shutdown.clone();
        let sc = session2_cancel.clone();
        let gs = get_session.clone();
        tokio::spawn(async move {
            hub.serve_connection_with_handshake_permit(
                conn1_s2_srv,
                ValidatedPipeClient {
                    pid: 5353,
                    session_id: 2,
                },
                sd,
                sc,
                gs,
                None,
            )
            .await;
        })
    };
    let conn1_s2_client = UserControlClient::connect_stream(conn1_s2_cli, 5353, 2)
        .await
        .expect("session 2 Conn #1 connect");

    let (c3_s2_srv, c3_s2_cli) = tokio::io::duplex(64 * 1024);
    let c3_s2_task = {
        let hub = user_hub.clone();
        let sd = shutdown.clone();
        let sc = session2_cancel.clone();
        let gs = get_session.clone();
        tokio::spawn(async move {
            hub.serve_connection_with_handshake_permit(
                c3_s2_srv,
                ValidatedPipeClient {
                    pid: 5353,
                    session_id: 2,
                },
                sd,
                sc,
                gs,
                None,
            )
            .await;
        })
    };
    let (c3_s2_client, _c3_s2_inbox) = CollabClient::connect_stream(
        c3_s2_cli,
        5353,
        2,
        vec![CAP_CLIPBOARD_V1.into()],
        CancellationToken::new(),
    )
    .await
    .expect("session 2 Conn #3 attach");

    let bridge_id_2 = collab_hub.active().expect("active bridge 2").bridge_id;
    assert!(bridge_id_2 > bridge_id_1);

    // 4f. Stale generation detach MUST NOT affect active bridge_id_2!
    assert!(!collab_hub.detach(bridge_id_1, "stale_detach"));
    assert_eq!(collab_hub.active().map(|a| a.bridge_id), Some(bridge_id_2));

    // 4g. Abrupt EOF on Conn #3 -> tears down within <= 2s without hanging!
    let t_eof = Instant::now();
    c3_s2_client.close("abrupt_eof").await;
    tokio::time::timeout(Duration::from_secs(2), c3_s2_task)
        .await
        .expect("Conn #3 server task must finish within 2s on abrupt EOF")
        .unwrap();
    assert!(t_eof.elapsed() <= Duration::from_secs(2));
    assert!(collab_hub.active().is_none());
    assert!(counting.detaches.lock().unwrap().contains(&bridge_id_2));

    // 4h. Fresh Conn #3 reattach under the same active Conn #1 succeeds cleanly!
    let (c3_s3_srv, c3_s3_cli) = tokio::io::duplex(64 * 1024);
    let c3_s3_task = {
        let hub = user_hub.clone();
        let sd = shutdown.clone();
        let sc = session2_cancel.clone();
        let gs = get_session.clone();
        tokio::spawn(async move {
            hub.serve_connection_with_handshake_permit(
                c3_s3_srv,
                ValidatedPipeClient {
                    pid: 5353,
                    session_id: 2,
                },
                sd,
                sc,
                gs,
                None,
            )
            .await;
        })
    };
    let (c3_s3_client, _c3_s3_inbox) = CollabClient::connect_stream(
        c3_s3_cli,
        5353,
        2,
        vec![CAP_CLIPBOARD_V1.into()],
        CancellationToken::new(),
    )
    .await
    .expect("reattached Conn #3");
    let bridge_id_3 = collab_hub.active().expect("active bridge 3").bridge_id;
    assert!(bridge_id_3 > bridge_id_2);

    let reply = c3_s3_client
        .conn()
        .call(
            |req_id| CollabControl::ClipboardCheckSelectionRequest {
                req_id,
                entry_id: 9,
            },
            Duration::from_secs(2),
        )
        .await
        .expect("reattached Conn #3 RPC works");
    assert!(matches!(
        reply,
        CollabControl::ClipboardCheckSelectionResponse { result: Ok(()), .. }
    ));

    // Clean shutdown.
    shutdown.cancel();
    c3_s3_client.close("test_cleanup").await;
    drop(conn1_s2_client);
    let _ = tokio::time::timeout(Duration::from_secs(2), c3_s3_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), conn1_s2_task).await;
    let _ = std::fs::remove_dir_all(&tmp_dir);

    // Ensure raw IpcFrame / unused warning avoided.
    let _ = std::mem::size_of::<IpcFrame>();
}

#[tokio::test]
async fn negotiated_capabilities_and_late_attachment_snapshot_match_handlers() {
    let hub = Arc::new(CollabHub::new());
    hub.register_handler(CountingSubsystem::new());
    let cancel = CancellationToken::new();
    let (client, _inbox, server_task) = connect_collab_pair(Arc::clone(&hub), cancel.clone()).await;
    assert!(!hub.drag_ready());
    assert_eq!(client.conn().capabilities(), &[CAP_CLIPBOARD_V1.to_owned()]);
    let receiver = hub.subscribe();
    assert_eq!(
        receiver.borrow().as_ref().map(|active| active.bridge_id),
        Some(client.bridge_id())
    );
    client.close("test_complete").await;
    cancel.cancel();
    server_task.await.unwrap();
    assert!(receiver.borrow().is_none());
}

#[tokio::test]
async fn late_drag_start_failure_preserves_clipboard_and_retries_on_same_conn3() {
    let hub = Arc::new(CollabHub::new());
    let clipboard = CountingSubsystem::new();
    hub.register_handler(clipboard.clone());
    let dir = std::env::temp_dir().join(format!(
        "miocube-collab-drag-start-test-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let input = NativeDesktopInput::open(dir.join("desktop-input.json")).unwrap();
    hub.register_handler(DragHostAttachAdapter::new(
        CompanionDesktopDragHost::new(hub.clone()),
        input.clone(),
    ));

    let conn1 = CancellationToken::new();
    let (client, _inbox, server) = connect_collab_with_caps(
        hub.clone(),
        conn1.child_token(),
        vec![CAP_CLIPBOARD_V1.into(), CAP_FILE_DRAG_V1.into()],
    )
    .await;
    let bridge = client.bridge_id();
    assert!(!input.has_drag_host());
    publish_clipboard_baseline(&hub, &client, 1).await;
    client.conn().publish_drag_ready(false).await.unwrap();
    let check = || {
        client.conn().call(
            |req_id| CollabControl::ClipboardCheckSelectionRequest {
                req_id,
                entry_id: 1,
            },
            Duration::from_secs(2),
        )
    };
    assert!(matches!(
        check().await.unwrap(),
        CollabControl::ClipboardCheckSelectionResponse { result: Ok(()), .. }
    ));
    assert!(!input.has_drag_host());
    assert!(hub.clipboard_ready());
    for ready in [true, true, false, true] {
        client.conn().publish_drag_ready(ready).await.unwrap();
        check().await.unwrap();
        assert_eq!(input.has_drag_host(), ready);
        assert!(hub.clipboard_ready());
        assert_eq!(hub.active().unwrap().bridge_id, bridge);
        assert!(clipboard.detaches.lock().unwrap().is_empty());
    }
    conn1.cancel();
    server.await.unwrap();
    assert!(!input.has_drag_host());
    assert_eq!(*clipboard.detaches.lock().unwrap(), [bridge]);
    std::fs::remove_dir_all(dir).unwrap();
}

const PINNED_OFFSET: u64 = 17;

// The same wire script answers requests at either end of a duplex Conn #3.
struct ClipboardStreamReply {
    len: u64,
    prefix_offset: u64,
    after_prefix: Option<(u64, &'static [u8])>,
    end_error: Option<&'static str>,
    resume: Option<Arc<Notify>>,
}

impl CollabSubsystemHandler for ClipboardStreamReply {
    fn capabilities(&self) -> &'static [&'static str] {
        &[CAP_CLIPBOARD_V1]
    }

    fn on_attach(&self, _attachment: &CollabAttachment) {}
    fn on_detach(&self, _bridge_id: u64, _reason: &str) {}

    fn handle_message(
        self: Arc<Self>,
        _bridge_id: u64,
        conn: &Arc<CollabConn>,
        message: &CollabControl,
    ) -> bool {
        use crate::windows_service::{
            collab_proto::{ClipboardChunkSubkind::*, ClipboardPayloadRef},
            ipc::BinaryChannelKind,
        };

        let payload = |stream_id| ClipboardPayloadRef::Stream {
            stream_id,
            total_len: self.len,
        };
        let (stream_id, start, subkind, reply) = match *message {
            CollabControl::ClipboardReadRequest {
                req_id, stream_id, ..
            } => (
                stream_id,
                0,
                CompanionToService,
                CollabControl::ClipboardReadResponse {
                    req_id,
                    result: Ok(payload(stream_id)),
                },
            ),
            CollabControl::ClipboardRenderFormatRequest {
                req_id, stream_id, ..
            } => (
                stream_id,
                0,
                RemoteToCompanion,
                CollabControl::ClipboardRenderFormatResponse {
                    req_id,
                    result: Ok(payload(stream_id)),
                },
            ),
            CollabControl::ClipboardPinFilesRequest { req_id, .. } => {
                return conn.send_control_reliable(CollabControl::ClipboardPinFilesResponse {
                    req_id,
                    result: Ok((
                        1,
                        FileSelectionManifest {
                            entries: vec![FileSelectionEntry {
                                path: "pinned.bin".into(),
                                directory: false,
                                size: PINNED_OFFSET + self.len,
                            }],
                        },
                    )),
                });
            }
            CollabControl::ClipboardPinnedFileStreamOpen {
                req_id,
                selection_id: 1,
                file_index: 0,
                offset: PINNED_OFFSET,
                stream_id,
            } => (
                stream_id,
                PINNED_OFFSET,
                CompanionToService,
                CollabControl::ClipboardPinnedFileStreamOpenResponse {
                    req_id,
                    result: Ok(PINNED_OFFSET + self.len),
                },
            ),
            CollabControl::ClipboardBeginPasteRequest { req_id, .. } => {
                return conn.send_control_reliable(CollabControl::ClipboardBeginPasteResponse {
                    req_id,
                    result: Ok(42),
                });
            }
            CollabControl::ClipboardVirtualFileOpenRequest {
                req_id,
                lease_id: 42,
                file_index: 0,
                offset: 0,
                stream_id,
            } => (
                stream_id,
                0,
                RemoteToCompanion,
                CollabControl::ClipboardVirtualFileOpenResponse {
                    req_id,
                    result: Ok(self.len),
                },
            ),
            _ => return false,
        };
        let conn = Arc::clone(conn);
        tokio::spawn(async move {
            let outgoing = conn
                .open_outgoing_stream(stream_id, BinaryChannelKind::ClipboardChunk, subkind as u8)
                .unwrap();
            outgoing
                .send_chunk(start + self.prefix_offset, b"abc")
                .await
                .unwrap();
            if let Some(resume) = &self.resume {
                conn.send_control(reply.clone()).await.unwrap();
                resume.notified().await;
            }
            if let Some((offset, chunk)) = self.after_prefix {
                outgoing.send_chunk(start + offset, chunk).await.unwrap();
            }
            outgoing
                .finish(self.end_error.map(str::to_owned))
                .await
                .unwrap();
            if self.resume.is_none() {
                conn.send_control(reply).await.unwrap();
            }
        });
        true
    }
}

#[tokio::test]
async fn clipboard_reads_require_contiguous_offsets_and_a_clean_end_in_both_directions() {
    use std::io::ErrorKind::{InvalidData, Other, UnexpectedEof};

    use ClipboardError::{Protocol, SourceUnavailable};

    // Each gap/overlap has the right total byte count. The two errors name
    // the representation result and the file reader's io::ErrorKind.
    let invalid_range = Some((Protocol, InvalidData));
    let past_end = Some((SourceUnavailable, InvalidData));
    let truncated = Some((SourceUnavailable, UnexpectedEof));
    let failed_end = Some((Protocol, Other));
    for (len, prefix_offset, after_prefix, end_error, failure) in [
        (6, 0, Some((3, &b"def"[..])), None, None),
        (6, 1, Some((3, &b"def"[..])), None, invalid_range),
        (6, 0, Some((4, &b"def"[..])), None, invalid_range),
        (6, 0, Some((2, &b"def"[..])), None, invalid_range),
        (3, 0, Some((3, &b""[..])), None, invalid_range),
        (3, 0, Some((3, &b"x"[..])), None, past_end),
        (6, 0, None, None, truncated),
        (3, 0, None, Some("source did not finish"), failed_end),
    ] {
        let reply = Arc::new(ClipboardStreamReply {
            len,
            prefix_offset,
            after_prefix,
            end_error,
            resume: None,
        });
        let hub = Arc::new(CollabHub::new());
        hub.register_handler(reply.clone());
        let (render_tx, _) = mpsc::channel(1);
        let (host, mut snapshots) = ServiceClipboardHost::new(
            hub.clone(),
            render_tx,
            Arc::new(Notify::new()),
            Arc::new(|_| {}),
        );
        hub.register_handler(host.clone());
        let cancel = CancellationToken::new();
        let (client, mut inbox, server) = connect_collab_pair(hub, cancel.clone()).await;
        let conn = client.conn().clone();
        let companion = tokio::spawn(async move {
            while let Some(message) = inbox.recv().await {
                reply
                    .clone()
                    .handle_message(conn.bridge_id(), &conn, &message);
            }
        });
        client
            .conn()
            .send_control(CollabControl::ClipboardSnapshot {
                revision: 1,
                formats: vec![Format::PlainUtf8, Format::FileSelection],
                owned: false,
            })
            .await
            .unwrap();
        let revision = tokio::time::timeout(
            Duration::from_secs(2),
            snapshots.wait_for(|snap| snap.formats.contains(&Format::FileSelection)),
        )
        .await
        .expect("clipboard snapshot propagated")
        .unwrap()
        .revision;
        let bridge = CompanionRemoteClipboardBridge::new(client.conn().clone());

        let expected = failure.map_or(Ok(b"abcdef".to_vec()), |(err, _)| Err(err));
        let read = host
            .read_if_current(SourceRead {
                revision,
                format: Format::PlainUtf8,
                permit: Arc::new(PeerPermit::companion_local()),
                cancel: cancel.clone(),
            })
            .await;
        assert_eq!(read, expected);
        assert_eq!(bridge.render_format(1, Format::PlainUtf8).await, expected);

        let selection = host.pin_file_selection(revision).await.unwrap();
        let mut pinned = selection.open_stream(0, PINNED_OFFSET).await.unwrap();
        assert_eq!(pinned.size(), PINNED_OFFSET + len);
        let lease = bridge.begin_paste(1, Format::FileSelection).await.unwrap();
        let mut paste = lease.open_file(0).await.unwrap();
        if prefix_offset == 0 {
            assert_eq!(&pinned.next_chunk().await.unwrap().unwrap()[..], b"abc");
            assert_eq!(&paste.next_chunk().await.unwrap().unwrap()[..], b"abc");
        }
        if let Some((_, kind)) = failure {
            let expected = if kind == UnexpectedEof {
                SourceUnavailable
            } else {
                Protocol
            };
            // A second read after an error must not turn it into a clean EOF.
            for _ in 0..2 {
                assert_eq!(pinned.next_chunk().await.unwrap_err(), expected);
                let err = paste.next_chunk().await.unwrap_err();
                assert_eq!(err.kind(), kind);
                if kind == Other {
                    assert_eq!(
                        err.get_ref()
                            .and_then(|e| e.downcast_ref::<ClipboardError>()),
                        Some(&Protocol)
                    );
                }
            }
        } else {
            assert_eq!(&pinned.next_chunk().await.unwrap().unwrap()[..], b"def");
            assert_eq!(&paste.next_chunk().await.unwrap().unwrap()[..], b"def");
            assert!(pinned.next_chunk().await.unwrap().is_none());
            assert!(paste.next_chunk().await.unwrap().is_none());
        }
        drop(lease);
        drop(selection);
        client.close("test_complete").await;
        cancel.cancel();
        server.await.unwrap();
        companion.await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn remote_virtual_file_waits_for_the_business_channel_result() {
    for (outage, recovered) in [(45, true), (61, false)] {
        let resume = Arc::new(Notify::new());
        let reply = Arc::new(ClipboardStreamReply {
            len: 6,
            prefix_offset: 0,
            after_prefix: recovered.then_some((3, b"def")),
            end_error: (!recovered).then_some("clipboard_transport_failed"),
            resume: Some(resume.clone()),
        });
        let hub = Arc::new(CollabHub::new());
        hub.register_handler(reply);
        let (client, _inbox, server) = connect_collab_pair(hub, CancellationToken::new()).await;
        let bridge = CompanionRemoteClipboardBridge::new(client.conn().clone());
        let lease = bridge.begin_paste(1, Format::FileSelection).await.unwrap();
        let mut file = lease.open_file(0).await.unwrap();
        assert_eq!(&file.next_chunk().await.unwrap().unwrap()[..], b"abc");
        {
            let mut next = std::pin::pin!(file.next_chunk());
            assert!(futures_util::poll!(&mut next).is_pending());
            tokio::time::advance(Duration::from_secs(outage)).await;
            assert!(futures_util::poll!(&mut next).is_pending());
            resume.notify_one();
            if recovered {
                assert_eq!(&next.await.unwrap().unwrap()[..], b"def");
            } else {
                let err = next.await.unwrap_err();
                assert_eq!(
                    err.get_ref()
                        .and_then(|e| e.downcast_ref::<ClipboardError>()),
                    Some(&ClipboardError::Transport)
                );
            }
        }
        if recovered {
            assert!(file.next_chunk().await.unwrap().is_none());
        }
        drop(lease);
        client.close("test_complete").await;
        server.await.unwrap();
    }
}

#[tokio::test]
async fn conn3_recovers_only_a_core_accepted_drawer_after_clear() {
    use super::collab_proto::{CAP_NOTIFICATIONS_V1, NotificationFrame, NotificationPayload};
    use crate::native_notifications::{NotificationBridgeUpdate, tests::RecoveryBridgeFixture};
    use miocube_core::notifications::{NotificationDrawer, WireFrame};
    use miocube_types::notifications::{
        NotificationCardDto, NotificationCounter, NotificationHostCommand, NotificationId,
    };

    let hub = Arc::new(CollabHub::new());
    hub.register_handler(CountingSubsystem::new());
    let cancel = CancellationToken::new();
    let (client, _inbox, server) = connect_collab_with_caps(
        hub.clone(),
        cancel.clone(),
        vec![CAP_NOTIFICATIONS_V1.into()],
    )
    .await;
    let conn = hub.active().unwrap().conn;
    let lane = conn.notification_lane().unwrap();
    let remote = client.conn().notification_lane().unwrap();
    let mut inbox = remote.take_receiver().unwrap();
    let user_session = NotificationCounter(9);
    let epoch = NotificationId([8; 16]);

    tokio::time::timeout(Duration::from_secs(3), async {
        assert!(lane.configure(1, false));
        assert!(matches!(
            inbox.recv().await,
            Some((1, _, NotificationFrame::Configure { .. }))
        ));

        let mut last_origin = None;
        for total in [63u8, 64, 0] {
            let mut bridge = RecoveryBridgeFixture::new(user_session, epoch);
            let origin_device_id = bridge.peer();
            last_origin = Some(origin_device_id);
            let mut drawer = NotificationDrawer::new(user_session);
            let visible = if total == 0 { 1 } else { 64 };
            for id in 0..visible {
                let seq = NotificationCounter(u64::from(id) + 1);
                bridge.receive(WireFrame::Upsert {
                    epoch,
                    seq,
                    birth: seq,
                    card: NotificationCardDto {
                        item_id: NotificationId([id; 16]),
                        revision: NotificationCounter(1),
                        app_name: "a".repeat(96),
                        title: Some("t".repeat(192)),
                        preview: Some("p".repeat(512)),
                        actions: Vec::new(),
                    },
                    remaining_ms: 60_000,
                    action_remaining_ms: 0,
                });
                let NotificationBridgeUpdate::Command(
                    command @ NotificationHostCommand::Show { .. },
                ) = bridge.updates.try_recv().unwrap()
                else {
                    panic!("expected a live card before interruption");
                };
                assert!(drawer.observe(0, &command));
            }
            assert_eq!(drawer.snapshot(0).len(), usize::from(visible));

            let generation = NotificationCounter(2);
            let WireFrame::Revalidate {
                nonce, mut known, ..
            } = bridge.reconnect(generation)
            else {
                panic!("expected a revalidation challenge");
            };
            assert_eq!(known.len(), usize::from(visible));
            assert!(lane.send(bridge.updates.try_recv().unwrap().into()));

            let barrier = NotificationCounter(u64::from(visible));
            for (rejected_generation, rejected_barrier) in [
                (NotificationCounter(1), barrier),
                (generation, NotificationCounter(0)),
            ] {
                bridge.receive(WireFrame::LiveSet {
                    epoch,
                    nonce,
                    generation: rejected_generation,
                    barrier: rejected_barrier,
                    live: Vec::new(),
                });
                assert!(matches!(
                    bridge.updates.try_recv(),
                    Err(mpsc::error::TryRecvError::Empty)
                ));
                assert_eq!(bridge.status().active_subscriptions, 0);
            }

            known.truncate(usize::from(total));
            bridge.receive(WireFrame::LiveSet {
                epoch,
                nonce,
                generation,
                barrier,
                live: known,
            });
            let recovery = bridge.updates.try_recv().unwrap();
            let NotificationBridgeUpdate::ReplaceScopeDrawer { items, .. } = &recovery else {
                panic!("expected a single native recovery batch, not a Show");
            };
            assert_eq!(items.len(), usize::from(total));
            let items = items.clone();
            assert!(matches!(
                bridge.updates.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
            assert_eq!(bridge.status().active_subscriptions, 1);
            assert_eq!(bridge.status().visible_cards, u16::from(total));
            assert!(lane.send(recovery.into()));

            let Some((1, _, NotificationFrame::Command(clear))) = inbox.recv().await else {
                panic!("expected ClearScope before recovery");
            };
            assert!(matches!(
                &clear,
                NotificationHostCommand::ClearScope {
                    user_session: session,
                    origin_device_id: origin,
                    epoch: scope_epoch,
                } if (*session, *origin, *scope_epoch) == (user_session, origin_device_id, epoch)
            ));
            assert!(drawer.observe(0, &clear));
            assert!(drawer.snapshot(0).is_empty());
            let Some((
                1,
                _,
                NotificationFrame::Recovery {
                    user_session: session,
                    origin_device_id: origin,
                    epoch: scope_epoch,
                    items: recovered,
                },
            )) = inbox.recv().await
            else {
                panic!("expected one complete recovery, including when empty");
            };
            assert_eq!(
                (session, origin, scope_epoch),
                (user_session, origin_device_id, epoch)
            );
            assert_eq!(recovered, items);
            assert!(drawer.replace_scope(0, user_session, origin_device_id, epoch, recovered));
            assert_eq!(drawer.snapshot(0), items);
        }
        let origin_device_id = last_origin.unwrap();
        assert!(lane.configure(2, false));
        assert!(matches!(
            inbox.recv().await,
            Some((2, _, NotificationFrame::Configure { .. }))
        ));
        // Use the same ordered writer queue for an old empty snapshot and a
        // current Start, so Start proves the old snapshot has already passed.
        for (bridge_generation, frame) in [
            (
                1,
                NotificationFrame::RecoveryPart {
                    user_session,
                    origin_device_id,
                    epoch,
                    offset: 0,
                    total: 0,
                    items: Vec::new(),
                },
            ),
            (2, NotificationFrame::Start { user_session }),
        ] {
            conn.send_control(CollabControl::Notification {
                bridge_id: conn.bridge_id(),
                bridge_generation,
                payload: NotificationPayload(serde_json::to_string(&frame).unwrap()),
            })
            .await
            .unwrap();
        }
        assert!(matches!(
            inbox.recv().await,
            Some((2, _, NotificationFrame::Start { user_session: received }))
                if received == user_session
        ));
        assert!(!remote.stopped.is_cancelled());
    })
    .await
    .expect("ordered Conn #3 notification recovery");

    cancel.cancel();
    server.await.unwrap();
}

#[tokio::test]
async fn notification_backpressure_retires_only_the_negotiated_lane() {
    use super::collab_proto::{CAP_NOTIFICATIONS_V1, NOTIFICATION_QUEUE_CAP, NotificationFrame};
    let hub = Arc::new(CollabHub::new());
    hub.register_handler(CountingSubsystem::new());
    let cancel = CancellationToken::new();
    let (client, _inbox, server) = connect_collab_with_caps(
        hub.clone(),
        cancel.clone(),
        vec![CAP_NOTIFICATIONS_V1.into(), CAP_CLIPBOARD_V1.into()],
    )
    .await;
    let lane = hub.active().unwrap().conn.notification_lane().unwrap();
    let remote = client.conn().notification_lane().unwrap();
    // Current-thread runtime: writer cannot drain between these sends.
    for _ in 0..NOTIFICATION_QUEUE_CAP {
        assert!(lane.send(NotificationFrame::Configure { enabled: false }));
    }
    assert!(!lane.send(NotificationFrame::Configure { enabled: true }));
    assert!(lane.stopped.is_cancelled());
    tokio::time::timeout(Duration::from_secs(2), remote.stopped.cancelled())
        .await
        .unwrap();
    remote.confirm_cleared();
    lane.wait_cleared().await.unwrap();
    publish_clipboard_baseline(&hub, &client, 1).await;
    let response = client
        .conn()
        .call(
            |req_id| CollabControl::ClipboardCheckSelectionRequest {
                req_id,
                entry_id: 1,
            },
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert!(matches!(
        response,
        CollabControl::ClipboardCheckSelectionResponse { result: Ok(()), .. }
    ));
    cancel.cancel();
    server.await.unwrap();
}

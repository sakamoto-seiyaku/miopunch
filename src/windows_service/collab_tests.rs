//! Cross-platform Conn #3 (`PipeRole::UserCollab`) integration tests over `tokio::io::duplex`.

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
    HostControl, UserControlEnvelope, UserControlRequest, UserControlResponse,
    UserControlServerMessage,
};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::{
    clipboard::{
        ClipboardError, EntryRef, EntryVersion, FileSelectionEntry, FileSelectionManifest, Format,
        HostRevision, PASTE_TIMEOUT,
    },
    clipboard_files::SelectionRoots,
    desktop_input::Point,
    desktop_stream_experiment::CtrlAltDelOutcome,
    native_client::{ClientError, NativeClient},
    native_desktop_input::{
        Capture, CaptureQueue, DesktopDragHost, DropCallbacks, FileDragSource, FocusStop,
        IncomingDrag, NativeDesktopInput, PrepareDrop,
    },
    native_file_transfer::{DragFile, DragSelection},
    system_clipboard::{
        ClipboardFuture, ClipboardHost, ClipboardLocalFileStream, DelayedEntry, FileChunk,
        PeerPermit, PinnedFileSelection, RenderRequest, Snapshot, SourceRead,
    },
    windows_service::{
        agent_bridge::{AgentBridgeHub, ServiceSasDispatcher},
        collab_bridge::{
            CollabAttachment, CollabClient, CollabConn, CollabHub, CollabSubsystemHandler,
            start_companion_drag,
        },
        collab_clipboard::{
            ClipboardFileReader, CompanionClipboardBackend, CompanionClipboardRunner,
            CompanionRemoteClipboardBridge, ServiceClipboardHost,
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
        user_bridge::{UserBridgeHub, UserControlClient},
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
        None,
        Arc::new(Mutex::new(None)),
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
        None,
        Arc::new(Mutex::new(None)),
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
    let detached = control
        .call(UserControlRequest::SetClipboardEnabled { enabled: true })
        .await?;
    assert!(matches!(detached, UserControlResponse::Error { message }
        if message == super::user_bridge::SERVICE_CLIPBOARD_UNAVAILABLE));

    let (companion, _messages, conn3) =
        connect_collab_pair(hub.collab_hub().clone(), shutdown.clone()).await;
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
    drop(client);
    control.disconnect();
    shutdown.cancel();
    companion.close("test_complete").await;
    conn1.await??;
    conn3.await?;
    host.shutdown().await;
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
        None,
        Arc::new(Mutex::new(None)),
        shutdown.clone(),
    );
    let (control, server) = hub.connect_control_duplex(4242, 1, shutdown.clone()).await.unwrap();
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
        control.call(UserControlRequest::Ping { seq: 42 }).await.unwrap(),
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
    let UserControlResponse::RecoveryCard { card_text } = result else {
        panic!("expected encrypted recovery card, got {result:?}");
    };
    assert!(crate::recovery_card::RecoveryCard::import_encrypted(&card_text, passphrase).is_ok());
    assert!(matches!(
        control.call(UserControlRequest::AcknowledgeRecoverySaved).await.unwrap(),
        UserControlResponse::Error { .. },
    ));

    control.disconnect();
    shutdown.cancel();
    server.await.unwrap().unwrap();
    hub.service_node_host().unwrap().shutdown().await;
}

#[tokio::test]
async fn old_service_welcome_never_receives_an_encrypted_export_request() {
    let (mut service, client) = tokio::io::duplex(8192);
    let server = tokio::spawn(async move {
        let mut reader = FrameReader::new();
        assert!(matches!(
            reader.read_control(&mut service).await.unwrap(),
            ControlMessage::Hello { role: PipeRole::UserCompanion, .. },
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
        assert!(matches!(request.request, UserControlRequest::Ping { seq: 9 }));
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
    let control = UserControlClient::connect_stream(client, 4242, 1).await.unwrap();
    assert!(!control.supports_encrypted_recovery_export());
    let error = control
        .call(UserControlRequest::ExportRecoveryCard {
            passphrase: "must not reach the old service".to_owned().into(),
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("upgrade_required"));
    assert!(matches!(
        control.call(UserControlRequest::Ping { seq: 9 }).await.unwrap(),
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

    let (client, inbox) = CollabClient::connect_stream(
        client_io,
        1001,
        1,
        vec![CAP_CLIPBOARD_V1.into(), CAP_FILE_DRAG_V1.into()],
        cancel,
    )
    .await
    .expect("CollabClient connect_stream");

    let active = hub
        .active()
        .expect("CollabAttached must publish the bridge");
    assert_eq!(active.bridge_id, client.conn().bridge_id());
    (client, inbox, server_task)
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
        Instant::now() + PASTE_TIMEOUT,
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
        })
    }
}

impl CompanionDragBackend for MockCompanionDragBackend {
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
//         (Zero-Spool Sequential Read + Backward-Seek Lazy Spool Cleanup)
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
    let (companion, mut messages, server) = connect_collab_pair(hub, shutdown.clone()).await;
    let entry = make_test_delayed_entry(1);

    tokio::time::timeout(Duration::from_secs(2), async {
        let mut install =
            Box::pin(host.install_delayed(entry.clone(), HostRevision(0), vec![Format::PlainUtf8]));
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
async fn bridged_clipboard_text_and_virtual_file_stream_roundtrip() {
    let hub = Arc::new(CollabHub::new());
    let (render_tx, mut render_rx) = mpsc::channel::<RenderRequest>(16);
    let wake = Arc::new(Notify::new());
    let rendered_outcomes = Arc::new(Mutex::new(Vec::<bool>::new()));
    let outcomes_cb = rendered_outcomes.clone();
    let (clip_host, mut changes_rx) = ServiceClipboardHost::new(
        hub.clone(),
        render_tx,
        wake,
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

    let rev = backend.set_local(
        vec![
            (Format::PlainUtf8, inline_text.clone()),
            (Format::ImagePng, large_png.clone()),
        ],
        vec![local_file_path.clone()],
    );

    // Wait for snapshot to propagate to ServiceClipboardHost.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if clip_host.observed().revision == rev {
                break;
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

    let pinned = clip_host
        .pin_file_selection(rev)
        .await
        .expect("pin local file selection");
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
        entries: vec![FileSelectionEntry {
            path: "archive.bin".into(),
            directory: false,
            size: vfile_size as u64,
        }],
    };
    let remote_manifest_wire = remote_manifest.to_wire().unwrap();
    let verified_count = Arc::new(AtomicUsize::new(0));

    // Spawn a simulated remote clipboard provider servicing `render_rx`.
    let provider_vfile = vfile_bytes.clone();
    let provider_text = remote_text.clone();
    let provider_png = remote_png.clone();
    let provider_verified = verified_count.clone();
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
                    lease.set_id("lease-1".into());
                    entry.set_paste(lease);
                    let _ = reply.send(Ok(()));
                }
                RenderRequest::FileStream {
                    expected_size,
                    chunks,
                    cancel: stream_cancel,
                    verified,
                    ..
                } => {
                    assert_eq!(expected_size, provider_vfile.len() as u64);
                    let bytes = provider_vfile.clone();
                    let verified_counter = provider_verified.clone();
                    tokio::spawn(async move {
                        let mut pos = 0usize;
                        while pos < bytes.len() {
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
                        if chunks.send(FileChunk::Eof).await.is_ok() && verified.await.is_ok() {
                            verified_counter.fetch_add(1, Ordering::AcqRel);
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

    // 6 MiB Virtual File: sequential zero-spool read!
    let lease = remote_bridge
        .begin_paste(entry_id, Format::FileSelection)
        .await
        .expect("begin_paste");
    let mut reader: ClipboardFileReader = remote_bridge
        .open_virtual_file(&lease, 0, 0)
        .await
        .expect("open_virtual_file");
    assert_eq!(reader.size(), vfile_size as u64);
    assert!(
        reader.spooled_path().is_none(),
        "sequential open must not create a %TEMP% spool"
    );

    let sequential = reader.read_all().await.expect("sequential 6 MiB read");
    assert_eq!(sequential.len(), vfile_size);
    assert_eq!(sequential, *vfile_bytes);
    assert!(
        reader.spooled_path().is_none(),
        "full 6 MiB sequential read must stay zero-spool (no %TEMP% file created)"
    );

    // Backward seek triggers lazy %TEMP% spool!
    reader.seek(4096).await.expect("backward seek to 4096");
    let spool_path = reader
        .spooled_path()
        .expect("backward seek must allocate lazy %TEMP% spool")
        .to_path_buf();
    assert!(
        spool_path.exists(),
        "spool file must exist while reader is alive"
    );

    let mut slice_a = vec![0u8; 8192];
    let mut got_a = 0;
    while got_a < slice_a.len() {
        let n = reader.read(&mut slice_a[got_a..]).await.unwrap();
        assert!(n > 0);
        got_a += n;
    }
    assert_eq!(slice_a, vfile_bytes[4096..4096 + 8192]);

    // Seek forward inside lazy spool and read at 3 MiB.
    let mid = 3 * 1024 * 1024;
    reader.seek(mid as u64).await.expect("seek to 3 MiB");
    let mut slice_b = vec![0u8; 4096];
    let mut got_b = 0;
    while got_b < slice_b.len() {
        let n = reader.read(&mut slice_b[got_b..]).await.unwrap();
        assert!(n > 0);
        got_b += n;
    }
    assert_eq!(slice_b, vfile_bytes[mid..mid + 4096]);

    // Drop reader -> %TEMP% spool MUST be unlinked!
    drop(reader);
    assert!(
        !spool_path.exists(),
        "lazy %TEMP% spool file must be removed on ClipboardFileReader::Drop"
    );

    drop(lease);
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
                    let (tx, rx) = oneshot::channel();
                    let _ = tx.send(Ok(()));
                    Ok(rx)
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
    let _inflight = drag_host
        .prepare_drop(
            sample_drag_selection(),
            CancellationToken::new(),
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
        &[CAP_CLIPBOARD_V1]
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
        None,
        Arc::new(Mutex::new(None)),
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
    let (client, drag) = start_companion_drag::<()>(client, || {
        panic!("a clipboard-only attachment must not start a drag adapter")
    })
    .await
    .unwrap();
    assert!(drag.is_none());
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
async fn failed_companion_drag_start_detaches_conn3_and_allows_reattach() {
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
    let (client, _inbox, server) = connect_collab_pair(hub.clone(), conn1.child_token()).await;
    let failed_bridge = client.bridge_id();
    assert!(input.has_drag_host());
    assert_eq!(*clipboard.attaches.lock().unwrap(), [failed_bridge]);

    let error = start_companion_drag::<()>(client, || {
        Err(std::io::Error::other(
            "injected edge thread startup failure",
        ))
    })
    .await
    .err()
    .expect("an advertised adapter startup failure must end the session");
    assert!(
        error
            .to_string()
            .contains("file drag backend failed to start")
    );
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("service must observe the disconnect")
        .unwrap();
    assert!(hub.active().is_none());
    assert!(!input.has_drag_host());
    assert_eq!(*clipboard.detaches.lock().unwrap(), [failed_bridge]);
    assert!(!conn1.is_cancelled());

    let (client, _inbox, server) = connect_collab_pair(hub.clone(), conn1.child_token()).await;
    let (client, backend) = start_companion_drag(client, || Ok(())).await.unwrap();
    assert!(backend.is_some());
    assert_ne!(client.bridge_id(), failed_bridge);
    assert!(input.has_drag_host());
    client.close("test_complete").await;
    server.await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

struct TruncatedVirtualFile {
    opens: AtomicUsize,
    first_offset: u64,
    advertised_size: u64,
    end_error: Option<&'static str>,
}

impl CollabSubsystemHandler for TruncatedVirtualFile {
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
        let CollabControl::ClipboardVirtualFileOpenRequest {
            req_id, stream_id, ..
        } = message
        else {
            return false;
        };
        let (req_id, stream_id) = (*req_id, *stream_id);
        let first = self.opens.fetch_add(1, Ordering::SeqCst) == 0;
        let first_offset = self.first_offset;
        let advertised_size = self.advertised_size;
        let end_error = self.end_error;
        let conn = Arc::clone(conn);
        tokio::spawn(async move {
            if !first {
                let _ = conn
                    .send_control(CollabControl::ClipboardVirtualFileOpenResponse {
                        req_id,
                        result: Err(ClipboardError::Gone),
                    })
                    .await;
                return;
            }
            let outgoing = conn
                .open_outgoing_stream(
                    stream_id,
                    crate::windows_service::ipc::BinaryChannelKind::ClipboardChunk,
                    crate::windows_service::collab_proto::ClipboardChunkSubkind::RemoteToCompanion
                        as u8,
                )
                .unwrap();
            conn.send_control(CollabControl::ClipboardVirtualFileOpenResponse {
                req_id,
                result: Ok(advertised_size),
            })
            .await
            .unwrap();
            outgoing.send_chunk(first_offset, b"abc").await.unwrap();
            outgoing.finish(end_error.map(str::to_owned)).await.unwrap();
        });
        true
    }
}

#[tokio::test]
async fn virtual_file_reports_truncation_and_failed_seek_keeps_previous_reader() {
    let hub = Arc::new(CollabHub::new());
    hub.register_handler(Arc::new(TruncatedVirtualFile {
        opens: AtomicUsize::new(0),
        first_offset: 0,
        advertised_size: 6,
        end_error: None,
    }));
    let cancel = CancellationToken::new();
    let (client, _inbox, server) = connect_collab_pair(hub, cancel.clone()).await;
    let mut reader = ClipboardFileReader::open(Arc::clone(client.conn()), 1, 0, 0)
        .await
        .unwrap();
    let mut first = [0; 1];
    assert_eq!(reader.read(&mut first).await.unwrap(), 1);
    assert_eq!(&first, b"a");
    assert_eq!(reader.seek(0).await, Err(ClipboardError::Gone));
    assert_eq!(reader.seek(5).await, Err(ClipboardError::Gone));
    assert_eq!(reader.position(), 1);
    assert!(reader.spooled_path().is_none());
    let mut tail = [0; 2];
    assert_eq!(reader.read(&mut tail).await.unwrap(), 2);
    assert_eq!(&tail, b"bc");
    assert_eq!(
        reader.read(&mut first).await.unwrap_err().kind(),
        std::io::ErrorKind::UnexpectedEof
    );
    client.close("test_complete").await;
    cancel.cancel();
    server.await.unwrap();
}

#[tokio::test]
async fn virtual_file_rejects_noncontiguous_chunk_offset() {
    let hub = Arc::new(CollabHub::new());
    hub.register_handler(Arc::new(TruncatedVirtualFile {
        opens: AtomicUsize::new(0),
        first_offset: 1,
        advertised_size: 6,
        end_error: None,
    }));
    let cancel = CancellationToken::new();
    let (client, _inbox, server) = connect_collab_pair(hub, cancel.clone()).await;
    let mut reader = ClipboardFileReader::open(Arc::clone(client.conn()), 1, 0, 0)
        .await
        .unwrap();
    let mut buf = [0; 8];
    assert_eq!(
        reader.read(&mut buf).await.unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
    assert_eq!(reader.position(), 0);
    client.close("test_complete").await;
    cancel.cancel();
    server.await.unwrap();
}

#[tokio::test]
async fn virtual_file_propagates_terminal_error_after_the_advertised_bytes() {
    let hub = Arc::new(CollabHub::new());
    hub.register_handler(Arc::new(TruncatedVirtualFile {
        opens: AtomicUsize::new(0),
        first_offset: 0,
        advertised_size: 3,
        end_error: Some("source did not finish"),
    }));
    let cancel = CancellationToken::new();
    let (client, _inbox, server) = connect_collab_pair(hub, cancel.clone()).await;
    let mut reader = ClipboardFileReader::open(Arc::clone(client.conn()), 1, 0, 0)
        .await
        .unwrap();
    assert!(reader.read_all().await.is_err());
    assert_eq!(reader.position(), 3);
    client.close("test_complete").await;
    cancel.cancel();
    server.await.unwrap();
}

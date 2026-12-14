use std::{
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use miocube_native::{
    file_transfer::{FileError, FileFuture, FileSource, FileState, FileTaskStatus},
    manual_admission::AdmissionStage,
    native_client::{FileReceiveFolder, NativeClient, OwnedFileSelection},
    native_network::NativeNetwork,
    resources::{Resource, ResourceConfig, ResourceTable, ResourceUse},
    service_policy,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
    time::{Instant, sleep, timeout},
};

struct SwitchableRelay {
    url: iroh::RelayUrl,
    blocked: Arc<AtomicBool>,
    bytes_per_sec: Arc<AtomicUsize>,
    cut_notify: Arc<Notify>,
    stop: tokio_util::sync::CancellationToken,
}

impl SwitchableRelay {
    async fn start(target: std::net::SocketAddr, initial_bytes_per_sec: usize) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let blocked = Arc::new(AtomicBool::new(false));
        let bytes_per_sec = Arc::new(AtomicUsize::new(initial_bytes_per_sec));
        let cut_notify = Arc::new(Notify::new());
        let stop = tokio_util::sync::CancellationToken::new();

        let blocked_accept = blocked.clone();
        let rate_accept = bytes_per_sec.clone();
        let cut_accept = cut_notify.clone();
        let stop_accept = stop.clone();

        tokio::spawn(async move {
            let mut circuits = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = stop_accept.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((peer, _)) = accepted else { break };
                        if blocked_accept.load(Ordering::Acquire) {
                            drop(peer);
                            continue;
                        }
                        let blocked_leg = blocked_accept.clone();
                        let rate_leg = rate_accept.clone();
                        let cut_leg = cut_accept.clone();
                        let stop_leg = stop_accept.clone();
                        circuits.spawn(async move {
                            let Ok(upstream) = TcpStream::connect(target).await else { return };
                            let _ = peer.set_nodelay(true);
                            let _ = upstream.set_nodelay(true);
                            let (pr, pw) = peer.into_split();
                            let (ur, uw) = upstream.into_split();
                            let _ = tokio::select! {
                                _ = stop_leg.cancelled() => (),
                                _ = cut_leg.notified() => (),
                                _ = pump(pr, uw, blocked_leg.clone(), rate_leg.clone()) => (),
                                _ = pump(ur, pw, blocked_leg, rate_leg) => (),
                            };
                        });
                    }
                    _ = circuits.join_next(), if !circuits.is_empty() => {}
                }
            }
        });

        Self {
            url: format!("http://{addr}").parse().unwrap(),
            blocked,
            bytes_per_sec,
            cut_notify,
            stop,
        }
    }

    fn set_rate(&self, bytes_per_sec: usize) {
        self.bytes_per_sec.store(bytes_per_sec, Ordering::Release);
    }

    fn cut(&self) {
        self.blocked.store(true, Ordering::Release);
        self.cut_notify.notify_waiters();
    }

    fn restore(&self) {
        self.blocked.store(false, Ordering::Release);
    }

    fn shutdown(&self) {
        self.stop.cancel();
        self.cut_notify.notify_waiters();
    }
}

async fn pump(
    mut read: tokio::net::tcp::OwnedReadHalf,
    mut write: tokio::net::tcp::OwnedWriteHalf,
    blocked: Arc<AtomicBool>,
    bytes_per_sec: Arc<AtomicUsize>,
) {
    let mut buf = [0u8; 8192];
    let mut next_allowed = Instant::now();
    loop {
        if blocked.load(Ordering::Acquire) {
            break;
        }
        let Ok(n) = read.read(&mut buf).await else {
            break;
        };
        if n == 0 || blocked.load(Ordering::Acquire) {
            break;
        }
        let rate = bytes_per_sec.load(Ordering::Acquire);
        if rate > 0 {
            let now = Instant::now();
            if next_allowed > now {
                sleep(next_allowed - now).await;
            }
            if blocked.load(Ordering::Acquire) {
                break;
            }
            next_allowed = Instant::now() + Duration::from_secs_f64(n as f64 / rate as f64);
        }
        if write.write_all(&buf[..n]).await.is_err() {
            break;
        }
    }
}

async fn spawn_relay() -> iroh_relay::server::Server {
    let mut config = iroh_relay::server::ServerConfig::default();
    config.relay = Some(iroh_relay::server::RelayConfig::new((
        Ipv4Addr::LOCALHOST,
        0,
    )));
    iroh_relay::server::Server::spawn(config).await.unwrap()
}

fn relay_resources(url: &iroh::RelayUrl, recovery_ms: u64) -> ResourceConfig {
    let mut resources = ResourceConfig::with_defaults(ResourceTable {
        revision: 1,
        resources: vec![Resource {
            url: url.to_string(),
            uses: [ResourceUse::DataRelay].into(),
            limitation: "owned relay for file lifecycle test".into(),
        }],
    });
    resources.udp_direct_disabled = true;
    resources.tcp_direct_disabled = true;
    resources.business_channel.recovery_ms = recovery_ms;
    resources
}

struct FilePair {
    root: tempfile::TempDir,
    provider: Option<NativeClient>,
    consumer: Option<NativeClient>,
    target: iroh::EndpointAddr,
    inbox: std::path::PathBuf,
}

impl FilePair {
    async fn start(relay_url: iroh::RelayUrl, recovery_ms: u64) -> Self {
        let root = tempfile::tempdir().unwrap();
        let resources = relay_resources(&relay_url, recovery_ms);
        let provider = NativeClient::create_with_resources(
            root.path().join("provider"),
            Ipv4Addr::LOCALHOST,
            resources.clone(),
        )
        .await
        .unwrap();
        provider
            .export_recovery_card_to(root.path().join("card"), Some("test-passphrase"))
            .await
            .unwrap();
        provider.acknowledge_recovery_saved().await.unwrap();
        let invitation = provider
            .issue_precode(service_policy::now() + 300, Some(1))
            .await
            .unwrap();
        let consumer = NativeClient::join_with_resources(
            root.path().join("consumer"),
            &invitation,
            Ipv4Addr::LOCALHOST,
            resources,
        )
        .await
        .unwrap();
        assert_eq!(
            consumer.request_admission(&invitation).await.unwrap(),
            AdmissionStage::Complete
        );
        let target = iroh::EndpointAddr::new(provider.address().id).with_relay_url(relay_url);
        let inbox = root.path().join("inbox");
        std::fs::create_dir(&inbox).unwrap();
        provider
            .set_file_receive_folder(FileReceiveFolder::ChosenDirectory(inbox.clone()))
            .await
            .unwrap();
        crate::common::grant_member_service(
            &provider,
            service_policy::Service::Files,
            [consumer.status().await.node.node_id],
        )
        .await
        .unwrap();
        provider.enable_preferred_files().await.unwrap();
        consumer.sync_services(target.clone()).await.unwrap();
        Self {
            root,
            provider: Some(provider),
            consumer: Some(consumer),
            target,
            inbox,
        }
    }

    fn provider(&self) -> &NativeClient {
        self.provider.as_ref().expect("provider open")
    }

    fn consumer(&self) -> &NativeClient {
        self.consumer.as_ref().expect("consumer open")
    }

    async fn restart_provider(&mut self) {
        if let Some(provider) = self.provider.take() {
            provider.close().await.unwrap();
        }
        let path = self.root.path().join("provider");
        let node = NativeNetwork::open(&path).await.unwrap();
        node.close().await;
        self.provider = Some(NativeClient::open(path, Ipv4Addr::LOCALHOST).await.unwrap());
    }

    async fn restart_consumer(&mut self) {
        if let Some(consumer) = self.consumer.take() {
            consumer.close().await.unwrap();
        }
        let path = self.root.path().join("consumer");
        self.consumer = Some(NativeClient::open(path, Ipv4Addr::LOCALHOST).await.unwrap());
    }

    async fn close(mut self) {
        if let Some(consumer) = self.consumer.take() {
            consumer.close().await.unwrap();
        }
        if let Some(provider) = self.provider.take() {
            provider.close().await.unwrap();
        }
    }
}

fn task_for(client: &NativeClient, id: &str) -> Option<FileTaskStatus> {
    client.file_tasks().into_iter().find(|task| task.id == id)
}

async fn wait_for(
    limit: Duration,
    label: &str,
    mut check: impl FnMut() -> bool,
    mut debug: impl FnMut() -> String,
) {
    if timeout(limit, async {
        while !check() {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .is_err()
    {
        panic!("condition timed out ({label}): {}", debug());
    }
}

fn pattern_bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|index| ((index.wrapping_mul(31) ^ (seed as usize)) % 251) as u8)
        .collect()
}

async fn submit_and_first_task(
    sender: &NativeClient,
    peer: iroh::EndpointId,
    paths: Vec<std::path::PathBuf>,
) -> Vec<String> {
    let selection = OwnedFileSelection::open(paths).await.unwrap();
    assert!(selection.source_error().is_none());
    let group_id = sender.submit_share(peer, selection).await.unwrap();
    let share = sender
        .file_shares()
        .into_iter()
        .find(|share| share.id == group_id)
        .unwrap();
    share.items.into_iter().map(|item| item.task_id).collect()
}

#[tokio::test]
async fn complex_directory_tree_empty_subdirs_duplicate_leaves_and_collisions() {
    let relay = spawn_relay().await;
    let pair = FilePair::start(relay.http_url().unwrap(), 15_000).await;

    // Pre-populate a colliding file in the receiver inbox so non-overwriting rename must be chosen.
    std::fs::write(pair.inbox.join("报价单.txt"), b"existing-original-file").unwrap();

    // Five entries exceed the active slots: four files (one colliding) and a tree with empty subdirs
    // and identically named leaf files in different subdirectories.
    let src = pair.root.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    let file_a = src.join("报价单.txt");
    let file_b = src.join("说明.bin");
    let file_b_bytes = pattern_bytes(192 * 1024, 7);
    std::fs::write(&file_a, b"new-quote-payload-v2").unwrap();
    std::fs::write(&file_b, &file_b_bytes).unwrap();

    let tree = src.join("项目资料");
    std::fs::create_dir_all(tree.join("空目录A")).unwrap();
    std::fs::create_dir_all(tree.join("深层/空目录B")).unwrap();
    std::fs::create_dir_all(tree.join("分区甲")).unwrap();
    std::fs::create_dir_all(tree.join("分区乙/子层")).unwrap();
    std::fs::write(tree.join("分区甲/readme.txt"), b"alpha-leaf-content").unwrap();
    std::fs::write(tree.join("分区乙/readme.txt"), b"beta-leaf-content-longer").unwrap();
    std::fs::write(tree.join("分区乙/子层/readme.txt"), b"deep-leaf-content").unwrap();

    let file_c = src.join("four.txt");
    let file_d = src.join("five.txt");
    std::fs::write(&file_c, b"four").unwrap();
    std::fs::write(&file_d, b"five").unwrap();
    let task_ids = submit_and_first_task(
        pair.consumer(),
        pair.target.id,
        vec![file_a, file_b, tree.clone(), file_c, file_d],
    )
    .await;
    assert_eq!(task_ids.len(), 5);
    assert_eq!(
        task_ids
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        5
    );

    for id in &task_ids {
        wait_for(
            Duration::from_secs(30),
            &format!("complete {id}"),
            || {
                task_for(pair.consumer(), id).is_some_and(|t| t.state == FileState::Complete)
                    && task_for(pair.provider(), id).is_some_and(|t| t.state == FileState::Complete)
            },
            || {
                format!(
                    "send={:?}, recv={:?}, shares={:?}",
                    task_for(pair.consumer(), id),
                    task_for(pair.provider(), id),
                    pair.consumer().file_shares()
                )
            },
        )
        .await;
    }

    // Verify receipts match and non-overwriting file collision avoidance worked.
    let quote_send = task_for(pair.consumer(), &task_ids[0]).unwrap();
    let quote_recv = task_for(pair.provider(), &task_ids[0]).unwrap();
    assert_eq!(quote_send.receipt, quote_recv.receipt);
    assert_eq!(
        quote_send.receipt.as_ref().unwrap().saved_name,
        "报价单 (2).txt"
    );
    let quote_saved = pair.provider().saved_file_path(&task_ids[0]).await.unwrap();
    assert_eq!(
        std::fs::read(&quote_saved).unwrap(),
        b"new-quote-payload-v2"
    );
    assert_eq!(
        std::fs::read(pair.inbox.join("报价单.txt")).unwrap(),
        b"existing-original-file"
    );

    let bin_saved = pair.provider().saved_file_path(&task_ids[1]).await.unwrap();
    assert_eq!(bin_saved.file_name().unwrap(), "说明.bin");
    assert_eq!(std::fs::read(&bin_saved).unwrap(), file_b_bytes);

    for (index, expected) in [(3, "four"), (4, "five")] {
        let path = pair
            .provider()
            .saved_file_path(&task_ids[index])
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), expected);
        assert_eq!(
            task_for(pair.provider(), &task_ids[index]).unwrap().receipt,
            task_for(pair.consumer(), &task_ids[index]).unwrap().receipt
        );
    }
    assert_eq!(std::fs::read_dir(&pair.inbox).unwrap().count(), 6);

    let tree_send = task_for(pair.consumer(), &task_ids[2]).unwrap();
    let tree_recv = task_for(pair.provider(), &task_ids[2]).unwrap();
    assert_eq!(tree_send.receipt, tree_recv.receipt);
    assert_eq!(tree_send.receipt.as_ref().unwrap().saved_name, "项目资料");
    let tree_saved = pair.provider().saved_file_path(&task_ids[2]).await.unwrap();
    assert!(tree_saved.join("空目录A").is_dir());
    assert!(tree_saved.join("深层/空目录B").is_dir());
    assert_eq!(
        std::fs::read(tree_saved.join("分区甲/readme.txt")).unwrap(),
        b"alpha-leaf-content"
    );
    assert_eq!(
        std::fs::read(tree_saved.join("分区乙/readme.txt")).unwrap(),
        b"beta-leaf-content-longer"
    );
    assert_eq!(
        std::fs::read(tree_saved.join("分区乙/子层/readme.txt")).unwrap(),
        b"deep-leaf-content"
    );

    // Sending a colliding directory tree must not overwrite the existing directory and
    // must save under an automatically suffixed name ("项目资料 (2)").
    std::fs::write(tree.join("分区甲/readme.txt"), b"must-not-overwrite").unwrap();
    let collide_ids = submit_and_first_task(pair.consumer(), pair.target.id, vec![tree]).await;
    let collide_id = &collide_ids[0];
    wait_for(
        Duration::from_secs(20),
        "directory collision saved with suffix",
        || {
            task_for(pair.consumer(), collide_id).is_some_and(|t| t.state == FileState::Complete)
                && task_for(pair.provider(), collide_id)
                    .is_some_and(|t| t.state == FileState::Complete)
        },
        || {
            format!(
                "send={:?}, recv={:?}",
                task_for(pair.consumer(), collide_id),
                task_for(pair.provider(), collide_id)
            )
        },
    )
    .await;
    let collide_send = task_for(pair.consumer(), collide_id).unwrap();
    let collide_recv = task_for(pair.provider(), collide_id).unwrap();
    assert_eq!(collide_send.receipt, collide_recv.receipt);
    assert_eq!(
        collide_send.receipt.as_ref().unwrap().saved_name,
        "项目资料 (2)"
    );
    let collide_saved = pair.provider().saved_file_path(collide_id).await.unwrap();
    assert_eq!(
        std::fs::read(collide_saved.join("分区甲/readme.txt")).unwrap(),
        b"must-not-overwrite"
    );
    // Original saved directory remains intact and uncorrupted.
    assert_eq!(
        std::fs::read(tree_saved.join("分区甲/readme.txt")).unwrap(),
        b"alpha-leaf-content"
    );

    pair.close().await;
    relay.shutdown().await.unwrap();
}

#[tokio::test]
async fn mid_transfer_receive_folder_switch_keeps_inflight_in_original_and_routes_new_to_updated() {
    let relay = spawn_relay().await;
    let proxy = SwitchableRelay::start(relay.http_addr().unwrap(), 768 * 1024).await;
    let pair = FilePair::start(proxy.url.clone(), 15_000).await;

    let inbox_next = pair.root.path().join("inbox-next");
    std::fs::create_dir(&inbox_next).unwrap();

    let src_dir = pair.root.path().join("src");
    std::fs::create_dir(&src_dir).unwrap();
    let big_file = src_dir.join("inflight.bin");
    let big_bytes = pattern_bytes(3 * 1024 * 1024, 19);
    std::fs::write(&big_file, &big_bytes).unwrap();

    let ids = submit_and_first_task(pair.consumer(), pair.target.id, vec![big_file]).await;
    let inflight_id = &ids[0];

    // Wait until transfer is genuinely mid-flight on the receiver.
    wait_for(
        Duration::from_secs(20),
        "inflight progress",
        || {
            task_for(pair.provider(), inflight_id)
                .is_some_and(|t| t.bytes >= 256 * 1024 && t.bytes < t.size && !t.state.terminal())
        },
        || {
            format!(
                "send={:?}, recv={:?}",
                task_for(pair.consumer(), inflight_id),
                task_for(pair.provider(), inflight_id)
            )
        },
    )
    .await;

    // Switch default receive folder mid-transfer.
    pair.provider()
        .set_file_receive_folder(FileReceiveFolder::ChosenDirectory(inbox_next.clone()))
        .await
        .unwrap();

    // Unthrottle so in-flight transfer finishes promptly.
    proxy.set_rate(0);
    wait_for(
        Duration::from_secs(30),
        "inflight complete",
        || {
            task_for(pair.consumer(), inflight_id).is_some_and(|t| t.state == FileState::Complete)
                && task_for(pair.provider(), inflight_id)
                    .is_some_and(|t| t.state == FileState::Complete)
        },
        || {
            format!(
                "send={:?}, recv={:?}",
                task_for(pair.consumer(), inflight_id),
                task_for(pair.provider(), inflight_id)
            )
        },
    )
    .await;

    let inflight_saved = pair.provider().saved_file_path(inflight_id).await.unwrap();
    assert_eq!(
        inflight_saved.parent().unwrap(),
        pair.inbox.canonicalize().unwrap()
    );
    assert_eq!(std::fs::read(&inflight_saved).unwrap(), big_bytes);
    assert!(!inbox_next.join("inflight.bin").exists());

    // Subsequent new transfer lands in inbox_next.
    let next_file = src_dir.join("after-switch.txt");
    std::fs::write(&next_file, b"routed-to-new-inbox").unwrap();
    let next_ids = submit_and_first_task(pair.consumer(), pair.target.id, vec![next_file]).await;
    let next_id = &next_ids[0];
    wait_for(
        Duration::from_secs(20),
        "next complete",
        || {
            task_for(pair.consumer(), next_id).is_some_and(|t| t.state == FileState::Complete)
                && task_for(pair.provider(), next_id)
                    .is_some_and(|t| t.state == FileState::Complete)
        },
        || {
            format!(
                "send={:?}, recv={:?}",
                task_for(pair.consumer(), next_id),
                task_for(pair.provider(), next_id)
            )
        },
    )
    .await;
    let next_saved = pair.provider().saved_file_path(next_id).await.unwrap();
    assert_eq!(
        next_saved.parent().unwrap(),
        inbox_next.canonicalize().unwrap()
    );
    assert_eq!(std::fs::read(&next_saved).unwrap(), b"routed-to-new-inbox");
    assert!(!pair.inbox.join("after-switch.txt").exists());

    pair.close().await;
    proxy.shutdown();
    relay.shutdown().await.unwrap();
}

#[cfg(all(target_os = "linux", feature = "miocube-test-hooks"))]
#[tokio::test]
async fn failed_receive_folder_edit_keeps_new_receipts_in_the_previous_folder() {
    let relay = spawn_relay().await;
    let mut pair = FilePair::start(relay.http_url().unwrap(), 15_000).await;
    let previous = pair.inbox.canonicalize().unwrap();
    let rejected = pair.root.path().join("rejected");
    std::fs::create_dir(&rejected).unwrap();
    let expected = (
        FileReceiveFolder::ChosenDirectory(pair.inbox.clone()),
        previous.clone(),
    );
    pair.provider().test_fail_next_local_policy_replace().await;
    assert!(
        pair.provider()
            .set_file_receive_folder(FileReceiveFolder::ChosenDirectory(rejected.clone()))
            .await
            .is_err()
    );
    assert_eq!(pair.provider().file_receive_folder().unwrap(), expected);

    for (name, cycle) in [
        ("still-active.txt", false),
        ("after-reenable.txt", true),
        ("after-reopen.txt", false),
    ] {
        if cycle {
            pair.provider().disable_files().await.unwrap();
            pair.provider().enable_preferred_files().await.unwrap();
        }
        if name == "after-reopen.txt" {
            pair.restart_provider().await;
        }
        assert_eq!(pair.provider().file_receive_folder().unwrap(), expected);
        pair.consumer()
            .sync_services(pair.target.clone())
            .await
            .unwrap();
        let path = pair.root.path().join(name);
        std::fs::write(&path, name).unwrap();
        let ids = submit_and_first_task(pair.consumer(), pair.target.id, vec![path]).await;
        let id = &ids[0];
        wait_for(
            Duration::from_secs(20),
            name,
            || {
                [pair.consumer(), pair.provider()].iter().all(|client| {
                    task_for(client, id).is_some_and(|task| task.state == FileState::Complete)
                })
            },
            || format!("receive task: {:?}", task_for(pair.provider(), id)),
        )
        .await;
        let saved = pair.provider().saved_file_path(id).await.unwrap();
        assert_eq!(saved, previous.join(name));
        assert_eq!(std::fs::read(saved).unwrap(), name.as_bytes());
        assert!(!rejected.join(name).exists());
    }

    pair.close().await;
    relay.shutdown().await.unwrap();
}

// Like a SAF selection, the readable object owns the temporary file. Only the
// test observes its path; the sender receives no path it could reopen.
struct StagedSource {
    file: tempfile::NamedTempFile,
    read: Arc<AtomicBool>,
}

impl StagedSource {
    fn new(root: &Path, bytes: &[u8]) -> Self {
        let mut file = tempfile::NamedTempFile::new_in(root).unwrap();
        std::io::Write::write_all(file.as_file_mut(), bytes).unwrap();
        Self {
            file,
            read: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl FileSource for StagedSource {
    fn read_at(&mut self, offset: u64, length: usize) -> FileFuture<'_, Vec<u8>> {
        use std::io::{Read, Seek, SeekFrom};
        Box::pin(async move {
            self.read.store(true, Ordering::Release);
            let file = self.file.as_file_mut();
            let mut bytes = vec![0; length];
            file.seek(SeekFrom::Start(offset))
                .and_then(|_| file.read_exact(&mut bytes))
                .map_err(|_| FileError::SourceFailed)?;
            Ok(bytes)
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RestartSource {
    OriginalPath,
    ReselectPath,
    Staged,
}

impl RestartSource {
    async fn reselect(self, pair: &FilePair, id: &str, bytes: &[u8]) -> Option<PathBuf> {
        match self {
            Self::OriginalPath => unreachable!("the original path needs no replacement"),
            Self::ReselectPath => {
                let path = pair.root.path().join("resume-me.bin");
                std::fs::write(&path, bytes).unwrap();
                pair.consumer()
                    .continue_file_from_path(id, path)
                    .await
                    .unwrap();
                None
            }
            Self::Staged => {
                let source = StagedSource::new(pair.root.path(), bytes);
                let path = source.file.path().to_owned();
                pair.consumer()
                    .continue_file_from_source(id, bytes.len() as u64, source)
                    .await
                    .unwrap();
                Some(path)
            }
        }
    }
}

#[tokio::test]
async fn outage_pause_never_auto_resumes_across_reconnect_or_restart_and_manual_continue_completes()
{
    restart_and_resume(RestartSource::OriginalPath).await;
}

#[tokio::test]
async fn restart_reselect_path_preserves_task_and_partial_after_mismatch() {
    restart_and_resume(RestartSource::ReselectPath).await;
}

#[tokio::test]
async fn restart_reselect_staged_source_preserves_task_and_partial_after_mismatch() {
    restart_and_resume(RestartSource::Staged).await;
}

async fn restart_and_resume(source: RestartSource) {
    let relay = spawn_relay().await;
    let proxy = SwitchableRelay::start(relay.http_addr().unwrap(), 768 * 1024).await;
    let mut pair = FilePair::start(proxy.url.clone(), 1_200).await;

    let src_dir = pair.root.path().join("src");
    std::fs::create_dir(&src_dir).unwrap();
    let file_path = src_dir.join("resume-me.bin");
    let payload = pattern_bytes(3 * 1024 * 1024, 43);
    let (id, original) = if source == RestartSource::Staged {
        let staged = StagedSource::new(&src_dir, &payload);
        let path = staged.file.path().to_owned();
        let id = pair
            .consumer()
            .start_file(
                pair.target.id,
                "resume-me.bin".into(),
                payload.len() as u64,
                staged,
            )
            .await
            .unwrap();
        (id, path)
    } else {
        std::fs::write(&file_path, &payload).unwrap();
        let ids =
            submit_and_first_task(pair.consumer(), pair.target.id, vec![file_path.clone()]).await;
        (ids[0].clone(), file_path)
    };

    // Wait until receiver has durable progress > 256 KiB and < full size, then cut relay.
    wait_for(
        Duration::from_secs(20),
        "outage midflight",
        || {
            task_for(pair.provider(), &id)
                .is_some_and(|t| t.bytes >= 256 * 1024 && t.bytes < t.size && !t.state.terminal())
        },
        || {
            format!(
                "send={:?}, recv={:?}",
                task_for(pair.consumer(), &id),
                task_for(pair.provider(), &id)
            )
        },
    )
    .await;
    proxy.cut();

    // Both sides must transition to Paused after QUIC idle timeout + recovery_ms expire.
    wait_for(
        Duration::from_secs(50),
        "both paused after cut",
        || {
            task_for(pair.consumer(), &id).is_some_and(|t| t.state == FileState::Paused)
                && task_for(pair.provider(), &id).is_some_and(|t| t.state == FileState::Paused)
        },
        || {
            format!(
                "send={:?}, recv={:?}",
                task_for(pair.consumer(), &id),
                task_for(pair.provider(), &id)
            )
        },
    )
    .await;

    let paused_recv = task_for(pair.provider(), &id).unwrap();
    assert!(paused_recv.bytes > 0 && paused_recv.bytes < payload.len() as u64);
    assert!(pair.provider().saved_file_path(&id).await.is_err());

    // Restore network and prove NO auto-resume happens on reconnect!
    proxy.set_rate(0);
    proxy.restore();
    pair.consumer()
        .sync_services(pair.target.clone())
        .await
        .unwrap();
    sleep(Duration::from_millis(1200)).await;
    assert_eq!(
        task_for(pair.consumer(), &id).unwrap().state,
        FileState::Paused,
        "sender must NOT auto-resume when peer becomes reachable again"
    );
    assert_eq!(
        task_for(pair.provider(), &id).unwrap().state,
        FileState::Paused,
        "receiver must remain Paused until sender manually continues"
    );

    // Close and reopen BOTH nodes and prove NO auto-resume happens across restart!
    assert!(original.exists());
    pair.restart_provider().await;
    pair.restart_consumer().await;
    if source == RestartSource::ReselectPath {
        std::fs::remove_file(&original).unwrap();
    }
    pair.provider().enable_preferred_files().await.unwrap();
    pair.consumer()
        .sync_services(pair.target.clone())
        .await
        .unwrap();
    sleep(Duration::from_millis(1200)).await;

    let after_restart_send = task_for(pair.consumer(), &id).unwrap();
    let after_restart_recv = task_for(pair.provider(), &id).unwrap();
    assert_eq!(after_restart_send.state, FileState::Paused);
    assert_eq!(after_restart_recv.state, FileState::Paused);
    assert!(
        after_restart_recv.bytes > 0 && after_restart_recv.bytes < payload.len() as u64,
        "receiver durable offset must survive restart: {after_restart_recv:?}"
    );
    let durable_offset = after_restart_recv.bytes;

    let replacement = if source == RestartSource::OriginalPath {
        pair.consumer().continue_file(&id).await.unwrap();
        None
    } else {
        assert!(!original.exists());
        if source == RestartSource::Staged {
            assert_eq!(after_restart_send.error, Some(FileError::SourceFailed));
        } else {
            pair.consumer().continue_file(&id).await.unwrap();
            wait_for(
                Duration::from_secs(20),
                "missing original needs reselection",
                || {
                    task_for(pair.consumer(), &id).is_some_and(|t| {
                        t.state == FileState::Paused && t.error == Some(FileError::SourceFailed)
                    })
                },
                || format!("{:?}", task_for(pair.consumer(), &id)),
            )
            .await;
        }
        assert!(!after_restart_send.can_check_saved);

        // A matching prefix with extra bytes must fail the size check. Changing
        // only an already-saved byte must fail the full digest check.
        let mut oversized = payload.clone();
        oversized.push(0);
        let mut changed_prefix = payload.clone();
        changed_prefix[0] ^= 1;
        for wrong in [oversized, changed_prefix] {
            let rejected = source.reselect(&pair, &id, &wrong).await;
            wait_for(
                Duration::from_secs(20),
                "wrong replacement rejected",
                || {
                    task_for(pair.consumer(), &id).is_some_and(|t| {
                        t.state == FileState::Paused
                            && t.error == Some(FileError::IntegrityMismatch)
                    })
                },
                || format!("{:?}", task_for(pair.consumer(), &id)),
            )
            .await;
            if let Some(path) = rejected {
                assert!(!path.exists(), "rejected staging file must be released");
            }
            let send = task_for(pair.consumer(), &id).unwrap();
            assert_eq!(send.bytes, after_restart_send.bytes);
            assert_eq!(send.resumed_bytes, after_restart_send.resumed_bytes);
            assert!(send.receipt.is_none());
            let recv = task_for(pair.provider(), &id).unwrap();
            assert_eq!(recv.state, FileState::Paused);
            assert_eq!(recv.bytes, durable_offset);
            assert!(pair.provider().saved_file_path(&id).await.is_err());
        }
        source.reselect(&pair, &id, &payload).await
    };
    wait_for(
        Duration::from_secs(30),
        "manual continue complete",
        || {
            task_for(pair.consumer(), &id).is_some_and(|t| t.state == FileState::Complete)
                && task_for(pair.provider(), &id).is_some_and(|t| t.state == FileState::Complete)
        },
        || {
            format!(
                "send={:?}, recv={:?}",
                task_for(pair.consumer(), &id),
                task_for(pair.provider(), &id)
            )
        },
    )
    .await;

    let final_send = task_for(pair.consumer(), &id).unwrap();
    let final_recv = task_for(pair.provider(), &id).unwrap();
    if let Some(path) = replacement {
        assert!(!path.exists(), "completed staging file must be released");
    }
    assert_eq!(pair.consumer().file_tasks().len(), 1);
    assert_eq!(pair.provider().file_tasks().len(), 1);
    assert_eq!(final_send.resumed_bytes, durable_offset);
    assert_eq!(final_recv.resumed_bytes, durable_offset);
    assert_eq!(final_send.receipt, final_recv.receipt);
    assert!(final_send.receipt.is_some());
    let saved = pair.provider().saved_file_path(&id).await.unwrap();
    assert_eq!(std::fs::read(&saved).unwrap(), payload);

    pair.close().await;
    proxy.shutdown();
    relay.shutdown().await.unwrap();
}

#[cfg(feature = "nat-lab-test-hooks")]
#[tokio::test]
async fn cancelled_saved_result_check_survives_reopen_without_the_source() {
    recover_saved_receipt(false).await;
}

#[cfg(feature = "nat-lab-test-hooks")]
#[tokio::test]
async fn staged_reselection_recovers_saved_receipt_without_reading_replacement() {
    recover_saved_receipt(true).await;
}

#[cfg(feature = "nat-lab-test-hooks")]
#[tokio::test]
async fn first_reply_survives_sender_checkpoint_prune_failure() {
    settle_first_reply("prune checkpoint").await;
}

#[cfg(feature = "nat-lab-test-hooks")]
#[tokio::test]
async fn failed_receipt_write_reopens_for_explicit_check_only() {
    settle_first_reply("persist receipt").await;
}

#[cfg(feature = "nat-lab-test-hooks")]
async fn settle_first_reply(fault: &'static str) {
    let relay = spawn_relay().await;
    let proxy = SwitchableRelay::start(relay.http_addr().unwrap(), 0).await;
    let mut pair = FilePair::start(proxy.url.clone(), 1_200).await;
    let source = pair.root.path().join("first-reply.txt");
    std::fs::write(&source, b"saved once").unwrap();
    pair.consumer().test_fail_file_settlement(fault);
    let id = pair
        .consumer()
        .send_file(pair.target.clone(), &source)
        .await
        .unwrap();
    assert_settlement(&mut pair, &id, &source, fault).await;
    pair.close().await;
    proxy.shutdown();
    relay.shutdown().await.unwrap();
}

#[cfg(feature = "nat-lab-test-hooks")]
async fn assert_settlement(pair: &mut FilePair, id: &str, source: &Path, fault: &'static str) {
    wait_for(
        Duration::from_secs(20),
        "verified save survives sender journal failure",
        || task_for(pair.consumer(), id).is_some_and(|t| t.state == FileState::Complete),
        || format!("{:?}", task_for(pair.consumer(), id)),
    )
    .await;
    let receipt = task_for(pair.provider(), id).unwrap().receipt.unwrap();
    let live = task_for(pair.consumer(), id).unwrap();
    assert_eq!(live.receipt.as_ref(), Some(&receipt));
    assert!(live.error.is_none() && !live.can_check_saved);
    assert_eq!(
        pair.consumer().test_file_settlement(),
        (Some((id.to_owned(), fault)), 0)
    );

    let journal = pair.root.path().join("consumer/file-tasks-v1");
    let checkpoint = journal.join(format!("{id}.json"));
    let terminal = journal.join(format!("{id}.sent"));
    assert!(checkpoint.is_file());
    assert_eq!(terminal.is_file(), fault == "prune checkpoint");
    pair.consumer.take().unwrap().close().await.unwrap();
    if source.exists() {
        std::fs::remove_file(source).unwrap();
    }
    pair.restart_consumer().await;
    if fault == "persist receipt" {
        pair.consumer()
            .sync_services(pair.target.clone())
            .await
            .unwrap();
        let pending = task_for(pair.consumer(), id).unwrap();
        assert_eq!(pending.state, FileState::ResultUnconfirmed);
        assert!(pending.can_check_saved && pending.receipt.is_none());
        assert_eq!(pending.attempts, live.attempts);
        assert_eq!(pair.consumer().test_file_settlement(), (None, 0));
        pair.consumer().check_file_result(id).await.unwrap();
        wait_for(
            Duration::from_secs(20),
            "explicit check recovers the original receipt",
            || task_for(pair.consumer(), id).is_some_and(|t| t.state == FileState::Complete),
            || format!("{:?}", task_for(pair.consumer(), id)),
        )
        .await;
        assert_eq!(
            task_for(pair.consumer(), id).unwrap().receipt.as_ref(),
            Some(&receipt)
        );
        assert_eq!(pair.consumer().test_file_settlement(), (None, 0));
        pair.restart_consumer().await;
    }
    let restored = task_for(pair.consumer(), id).unwrap();
    assert_eq!(restored.state, FileState::Complete);
    assert_eq!(restored.receipt.as_ref(), Some(&receipt));
    assert!(!restored.can_check_saved && restored.error.is_none());
    assert_eq!(restored.attempts, live.attempts);
    assert_eq!(pair.consumer().test_file_settlement(), (None, 0));
    assert!(!checkpoint.try_exists().unwrap());
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(terminal).unwrap()).unwrap();
    assert_eq!(record["state"], "sent");
    assert_eq!(record["receipt"], serde_json::to_value(&receipt).unwrap());
    assert_eq!(std::fs::read_dir(&pair.inbox).unwrap().count(), 1);
    assert_eq!(
        std::fs::read(pair.inbox.join(&receipt.saved_name)).unwrap(),
        b"saved once"
    );
}

#[cfg(feature = "nat-lab-test-hooks")]
async fn recover_saved_receipt(reselect: bool) {
    use miocube_native::file_transfer::TestReply;

    let relay = spawn_relay().await;
    let proxy = SwitchableRelay::start(relay.http_addr().unwrap(), 0).await;
    let mut pair = FilePair::start(proxy.url.clone(), 1_200).await;
    let name = "saved-without-reply.txt";
    let source = pair.root.path().join(name);
    std::fs::write(&source, b"saved once").unwrap();
    pair.provider()
        .test_drop_file_reply(name.into(), TestReply::HoldSaved);
    let id = pair
        .consumer()
        .send_file(pair.target.clone(), &source)
        .await
        .unwrap();
    wait_for(
        Duration::from_secs(20),
        "receiver published before replying",
        || task_for(pair.provider(), &id).is_some_and(|t| t.state == FileState::Complete),
        || format!("{:?}", task_for(pair.provider(), &id)),
    )
    .await;
    let receipt = task_for(pair.provider(), &id).unwrap().receipt.unwrap();
    proxy.cut();
    assert!(pair.consumer().cancel_file(&id).unwrap());
    wait_for(
        Duration::from_secs(5),
        "sender stopped waiting for first receipt",
        || task_for(pair.consumer(), &id).is_some_and(|t| t.state == FileState::ResultUnconfirmed),
        || format!("{:?}", task_for(pair.consumer(), &id)),
    )
    .await;

    let record = pair
        .root
        .path()
        .join("consumer/file-tasks-v1")
        .join(format!("{id}.json"));
    let checkpoint = std::fs::read(&record).unwrap();
    pair.consumer().check_file_result(&id).await.unwrap();
    wait_for(
        Duration::from_secs(5),
        "manual check in progress while relay is down",
        || task_for(pair.consumer(), &id).is_some_and(|t| t.state == FileState::CheckingResult),
        || format!("{:?}", task_for(pair.consumer(), &id)),
    )
    .await;
    assert!(pair.consumer().cancel_file(&id).unwrap());
    wait_for(
        Duration::from_secs(5),
        "only the manual check stopped",
        || task_for(pair.consumer(), &id).is_some_and(|t| t.state == FileState::ResultUnconfirmed),
        || format!("{:?}", task_for(pair.consumer(), &id)),
    )
    .await;
    let stopped = task_for(pair.consumer(), &id).unwrap();
    assert_eq!(stopped.error, Some(FileError::ResultUnconfirmed));
    assert!(stopped.can_check_saved && stopped.receipt.is_none());
    assert_eq!(std::fs::read(&record).unwrap(), checkpoint);

    pair.consumer.take().unwrap().close().await.unwrap();
    std::fs::remove_file(&source).unwrap();
    pair.restart_consumer().await;
    pair.consumer()
        .test_fail_file_settlement("prune checkpoint");
    proxy.restore();
    pair.consumer()
        .sync_services(pair.target.clone())
        .await
        .unwrap();
    let restored = task_for(pair.consumer(), &id).unwrap();
    assert_eq!(restored.state, FileState::ResultUnconfirmed);
    assert!(restored.can_check_saved && restored.receipt.is_none());
    assert_eq!(restored.bytes, stopped.bytes);
    assert_eq!(restored.resumed_bytes, stopped.resumed_bytes);
    let probe = if reselect {
        let staged = StagedSource::new(pair.root.path(), b"wrong data");
        let probe = (staged.file.path().to_owned(), staged.read.clone());
        pair.consumer()
            .continue_file_from_source(&id, restored.size, staged)
            .await
            .unwrap();
        Some(probe)
    } else {
        pair.consumer().check_file_result(&id).await.unwrap();
        None
    };
    assert_settlement(&mut pair, &id, &source, "prune checkpoint").await;
    assert_eq!(
        task_for(pair.consumer(), &id).unwrap().receipt,
        Some(receipt)
    );
    if let Some((path, read)) = probe {
        assert!(!read.load(Ordering::Acquire));
        assert!(!path.exists());
    }

    pair.close().await;
    proxy.shutdown();
    relay.shutdown().await.unwrap();
}

#[tokio::test]
async fn clear_partial_and_abandon_persist_across_restart_and_signal_restart_required() {
    let relay = spawn_relay().await;
    let proxy = SwitchableRelay::start(relay.http_addr().unwrap(), 768 * 1024).await;
    let mut pair = FilePair::start(proxy.url.clone(), 1_200).await;

    let src_dir = pair.root.path().join("src");
    std::fs::create_dir(&src_dir).unwrap();
    let clear_file = src_dir.join("clear-me.bin");
    std::fs::write(&clear_file, pattern_bytes(3 * 1024 * 1024, 91)).unwrap();

    // 1) Pause transfer, receiver clears partial, restart receiver, sender clicks Continue -> RestartRequired.
    let ids = submit_and_first_task(pair.consumer(), pair.target.id, vec![clear_file]).await;
    let clear_id = ids[0].clone();
    wait_for(
        Duration::from_secs(20),
        "clear midflight",
        || {
            task_for(pair.provider(), &clear_id)
                .is_some_and(|t| t.bytes >= 256 * 1024 && t.bytes < t.size && !t.state.terminal())
        },
        || {
            format!(
                "send={:?}, recv={:?}",
                task_for(pair.consumer(), &clear_id),
                task_for(pair.provider(), &clear_id)
            )
        },
    )
    .await;
    proxy.cut();
    wait_for(
        Duration::from_secs(50),
        "clear both paused",
        || {
            task_for(pair.consumer(), &clear_id).is_some_and(|t| t.state == FileState::Paused)
                && task_for(pair.provider(), &clear_id)
                    .is_some_and(|t| t.state == FileState::Paused)
        },
        || {
            format!(
                "send={:?}, recv={:?}",
                task_for(pair.consumer(), &clear_id),
                task_for(pair.provider(), &clear_id)
            )
        },
    )
    .await;

    let staging_path = task_for(pair.provider(), &clear_id)
        .unwrap()
        .local_path
        .expect("paused receive should expose staging path");
    assert!(Path::new(&staging_path).exists());

    pair.provider().clear_file_partial(&clear_id).await.unwrap();
    assert!(task_for(pair.provider(), &clear_id).is_none());
    assert!(!Path::new(&staging_path).exists());

    // Restart receiver: cleared confirmation must survive restart.
    pair.restart_provider().await;
    pair.provider().enable_preferred_files().await.unwrap();
    assert!(task_for(pair.provider(), &clear_id).is_none());

    // Restore network and have sender attempt manual Continue -> must report RestartRequired.
    proxy.set_rate(0);
    proxy.restore();
    pair.consumer()
        .sync_services(pair.target.clone())
        .await
        .unwrap();
    pair.consumer().continue_file(&clear_id).await.unwrap();
    wait_for(
        Duration::from_secs(20),
        "restart required",
        || {
            task_for(pair.consumer(), &clear_id).is_some_and(|t| {
                t.state == FileState::Paused && t.error == Some(FileError::RestartRequired)
            })
        },
        || {
            format!(
                "send={:?}, recv={:?}",
                task_for(pair.consumer(), &clear_id),
                task_for(pair.provider(), &clear_id)
            )
        },
    )
    .await;
    assert!(pair.provider().saved_file_path(&clear_id).await.is_err());

    // A restart verdict is durable metadata, not a path or a reusable reader.
    let path = pair
        .root
        .path()
        .join("consumer/file-tasks-v1")
        .join(format!("{clear_id}.json"));
    let record: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(record["checkpoint"]["restart_required"], true);
    assert_eq!(record["checkpoint"]["commit_possible"], false);
    assert!(record["source"]["path"].is_null());
    pair.restart_consumer().await;
    let restarted = task_for(pair.consumer(), &clear_id).unwrap();
    assert_eq!(restarted.state, FileState::Paused);
    assert_eq!(restarted.error, Some(FileError::RestartRequired));
    assert!(!restarted.can_check_saved);
    assert!(!restarted.retain_source());

    // Sender abandons the RestartRequired task -> disappears and persists across restart.
    pair.consumer().abandon_file(&clear_id).unwrap();
    assert!(task_for(pair.consumer(), &clear_id).is_none());
    pair.restart_consumer().await;
    assert!(task_for(pair.consumer(), &clear_id).is_none());

    // 2) Pause second transfer, sender abandons while disconnected, restart sender,
    //    restore network and verify receiver reconciles and cleans its partial.
    proxy.set_rate(768 * 1024);
    let abandon_file = src_dir.join("abandon-me.bin");
    std::fs::write(&abandon_file, pattern_bytes(3 * 1024 * 1024, 107)).unwrap();
    let sibling = src_dir.join("keep.txt");
    std::fs::write(&sibling, b"keep").unwrap();
    let ids2 =
        submit_and_first_task(pair.consumer(), pair.target.id, vec![abandon_file, sibling]).await;
    let abandon_id = ids2[0].clone();
    wait_for(
        Duration::from_secs(20),
        "abandon midflight",
        || {
            task_for(pair.consumer(), &ids2[1]).is_some_and(|t| t.state == FileState::Complete)
                && task_for(pair.provider(), &abandon_id).is_some_and(|t| {
                    t.bytes >= 256 * 1024 && t.bytes < t.size && !t.state.terminal()
                })
        },
        || {
            format!(
                "send={:?}, recv={:?}",
                task_for(pair.consumer(), &abandon_id),
                task_for(pair.provider(), &abandon_id)
            )
        },
    )
    .await;
    proxy.cut();
    wait_for(
        Duration::from_secs(50),
        "abandon both paused",
        || {
            task_for(pair.consumer(), &abandon_id).is_some_and(|t| t.state == FileState::Paused)
                && task_for(pair.provider(), &abandon_id)
                    .is_some_and(|t| t.state == FileState::Paused)
        },
        || {
            format!(
                "send={:?}, recv={:?}",
                task_for(pair.consumer(), &abandon_id),
                task_for(pair.provider(), &abandon_id)
            )
        },
    )
    .await;

    let staging2 = task_for(pair.provider(), &abandon_id)
        .unwrap()
        .local_path
        .expect("paused receive staging path");
    assert!(Path::new(&staging2).exists());

    // A check-only action on a partial checkpoint must not cancel the original send.
    pair.consumer()
        .check_file_result(&abandon_id)
        .await
        .unwrap();
    wait_for(
        Duration::from_secs(5),
        "checking the offline partial",
        || {
            task_for(pair.consumer(), &abandon_id)
                .is_some_and(|t| t.state == FileState::CheckingResult)
        },
        || format!("{:?}", task_for(pair.consumer(), &abandon_id)),
    )
    .await;
    assert!(pair.consumer().cancel_file(&abandon_id).unwrap());
    wait_for(
        Duration::from_secs(5),
        "check cancelled but task still retained",
        || {
            task_for(pair.consumer(), &abandon_id).is_some_and(|t| {
                t.state == FileState::ResultUnconfirmed && t.can_check_saved && t.receipt.is_none()
            })
        },
        || format!("{:?}", task_for(pair.consumer(), &abandon_id)),
    )
    .await;

    // Only explicit abandonment releases the retained task while offline.
    pair.consumer().abandon_file(&abandon_id).unwrap();
    assert!(task_for(pair.consumer(), &abandon_id).is_none());

    let groups = pair.consumer().file_shares();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].items.len(), 1);
    assert_eq!(groups[0].items[0].task_id, ids2[1]);
    assert_eq!(std::fs::read(pair.inbox.join("keep.txt")).unwrap(), b"keep");

    // Restart sender -> still gone.
    pair.restart_consumer().await;
    assert!(task_for(pair.consumer(), &abandon_id).is_none());
    assert_eq!(
        task_for(pair.provider(), &abandon_id).unwrap().state,
        FileState::Paused,
        "offline abandonment is not a release confirmation"
    );
    assert!(staging2.exists());

    // Restore network and trigger receiver reconciliation (reopen provider or sync).
    proxy.set_rate(0);
    proxy.restore();
    pair.restart_provider().await;
    pair.provider().enable_preferred_files().await.unwrap();
    pair.consumer()
        .sync_services(pair.target.clone())
        .await
        .unwrap();
    // Reconcile runs on provider member connection/sync; wait for partial cleanup.
    wait_for(
        Duration::from_secs(25),
        "provider reconciles abandoned partial",
        || task_for(pair.provider(), &abandon_id).is_none() && !Path::new(&staging2).exists(),
        || {
            format!(
                "send={:?}, recv={:?}, staging_exists={}",
                task_for(pair.consumer(), &abandon_id),
                task_for(pair.provider(), &abandon_id),
                Path::new(&staging2).exists()
            )
        },
    )
    .await;

    pair.close().await;
    proxy.shutdown();
    relay.shutdown().await.unwrap();
}

#[tokio::test]
async fn transient_outage_within_recovery_window_completes_transparently_in_same_task() {
    repeated_file_outage(false).await;
}

#[tokio::test]
async fn revocation_during_second_outage_discards_partial_without_waiting_for_recovery() {
    repeated_file_outage(true).await;
}

async fn repeated_file_outage(revoke: bool) {
    let relay = spawn_relay().await;
    let proxy = SwitchableRelay::start(relay.http_addr().unwrap(), 768 * 1024).await;
    let pair = FilePair::start(proxy.url.clone(), 15_000).await;

    let src_dir = pair.root.path().join("src");
    std::fs::create_dir(&src_dir).unwrap();
    let file_path = src_dir.join("transparent-recovery.bin");
    let payload = pattern_bytes(3 * 1024 * 1024, 67);
    std::fs::write(&file_path, &payload).unwrap();

    let ids = submit_and_first_task(pair.consumer(), pair.target.id, vec![file_path]).await;
    let id = ids[0].clone();

    // Wait until transfer is genuinely mid-flight on the receiver.
    wait_for(
        Duration::from_secs(20),
        "transient outage midflight",
        || {
            task_for(pair.provider(), &id)
                .is_some_and(|t| t.bytes >= 256 * 1024 && t.bytes < t.size && !t.state.terminal())
        },
        || {
            format!(
                "send={:?}, recv={:?}",
                task_for(pair.consumer(), &id),
                task_for(pair.provider(), &id)
            )
        },
    )
    .await;

    // Cut the relay link and drop the active QUIC carrier so both endpoints enter
    // BusinessChannel recovery while the network is actually unreachable.
    proxy.cut();
    pair.consumer().disconnect_file(&id).unwrap();
    pair.provider().disconnect_file(&id).unwrap();

    // Hold a short outage well within recovery_ms (15_000 ms) and confirm neither side pauses.
    let outage_end = Instant::now() + Duration::from_millis(1_500);
    while Instant::now() < outage_end {
        let send = task_for(pair.consumer(), &id).expect("sender task present during outage");
        let recv = task_for(pair.provider(), &id).expect("receiver task present during outage");
        assert_ne!(
            send.state,
            FileState::Paused,
            "sender must not enter Paused during short outage within recovery_ms: {send:?}"
        );
        assert_ne!(
            recv.state,
            FileState::Paused,
            "receiver must not enter Paused during short outage within recovery_ms: {recv:?}"
        );
        assert!(
            !send.state.terminal() && !recv.state.terminal(),
            "task must stay active during short outage: send={send:?}, recv={recv:?}"
        );
        sleep(Duration::from_millis(50)).await;
    }

    // Keep the rate cap until the replacement carries new bytes. The next
    // cut must hit the same live task, not the already discarded first pair.
    let before = task_for(pair.provider(), &id).unwrap();
    let channel = before.transport.unwrap()["channel_id"].clone();
    assert!(channel.is_string());
    proxy.restore();
    wait_for(
        Duration::from_secs(15),
        "first replacement advances the original task",
        || {
            let recv = task_for(pair.provider(), &id).unwrap();
            let send = task_for(pair.consumer(), &id).unwrap();
            for task in [&recv, &send] {
                assert!(task.state.active(), "{task:?}");
                let transport = task.transport.as_ref().unwrap();
                assert_eq!(transport["channel_id"], channel);
                if transport["channel_carrier_replacements"].as_u64().unwrap() == 0 {
                    return false;
                }
            }
            recv.bytes > before.bytes && recv.bytes < recv.size
        },
        || format!("receiver={:?}", task_for(pair.provider(), &id)),
    )
    .await;
    proxy.cut();
    pair.consumer().disconnect_file(&id).unwrap();
    pair.provider().disconnect_file(&id).unwrap();

    if revoke {
        let provider = pair.provider();
        timeout(Duration::from_secs(5), async {
            provider
                .set_local_service_peer_rule(
                    service_policy::Service::Files,
                    pair.consumer().status().await.node.node_id,
                    false,
                )
                .await
                .unwrap();
            loop {
                let task = task_for(provider, &id).unwrap();
                assert!(task.receipt.is_none());
                if task.state.terminal() {
                    assert_eq!(task.error, Some(FileError::AccessRevoked));
                    if std::fs::read_dir(&pair.inbox).unwrap().next().is_none() {
                        break;
                    }
                }
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("revocation waited for recovery");
        proxy.restore();
        pair.close().await;
        proxy.shutdown();
        relay.shutdown().await.unwrap();
        return;
    }

    proxy.set_rate(0);
    proxy.restore();
    wait_for(
        Duration::from_secs(30),
        "transparent recovery complete",
        || {
            let send = task_for(pair.consumer(), &id).expect("sender task present");
            let recv = task_for(pair.provider(), &id).expect("receiver task present");
            assert_ne!(
                send.state,
                FileState::Paused,
                "sender entered Paused during transient recovery: {send:?}"
            );
            assert_ne!(
                recv.state,
                FileState::Paused,
                "receiver entered Paused during transient recovery: {recv:?}"
            );
            assert_ne!(send.state, FileState::Failed, "sender failed: {send:?}");
            assert_ne!(recv.state, FileState::Failed, "receiver failed: {recv:?}");
            send.state == FileState::Complete && recv.state == FileState::Complete
        },
        || {
            format!(
                "send={:?}, recv={:?}",
                task_for(pair.consumer(), &id),
                task_for(pair.provider(), &id)
            )
        },
    )
    .await;

    let final_send = task_for(pair.consumer(), &id).unwrap();
    let final_recv = task_for(pair.provider(), &id).unwrap();
    assert_eq!(
        final_send.attempts, 1,
        "must finish in same task: {final_send:?}"
    );
    assert_eq!(
        final_recv.attempts, 1,
        "must finish in same task: {final_recv:?}"
    );
    assert_eq!(
        final_send.resumed_bytes, 0,
        "transparent BusinessChannel recovery must not trigger paused-task resume: {final_send:?}"
    );
    assert_eq!(
        final_recv.resumed_bytes, 0,
        "transparent BusinessChannel recovery must not trigger paused-task resume: {final_recv:?}"
    );

    let send_transport = final_send
        .transport
        .as_ref()
        .expect("sender transport status");
    let recv_transport = final_recv
        .transport
        .as_ref()
        .expect("receiver transport status");
    assert_eq!(send_transport["channel_id"], channel);
    assert_eq!(recv_transport["channel_id"], channel);
    assert!(
        send_transport["channel_carrier_replacements"]
            .as_u64()
            .unwrap_or(0)
            >= 2,
        "sender must have replaced carrier via BusinessChannel: {send_transport:?}"
    );
    assert!(
        recv_transport["channel_carrier_replacements"]
            .as_u64()
            .unwrap_or(0)
            >= 2,
        "receiver must have replaced carrier via BusinessChannel: {recv_transport:?}"
    );

    assert_eq!(final_send.receipt, final_recv.receipt);
    assert!(final_send.receipt.is_some());
    let saved = pair.provider().saved_file_path(&id).await.unwrap();
    assert_eq!(std::fs::read(&saved).unwrap(), payload);

    pair.close().await;
    proxy.shutdown();
    relay.shutdown().await.unwrap();
}

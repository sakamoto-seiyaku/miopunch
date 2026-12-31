use super::*;
use crate::resources::{Resource, ResourceConfig, ResourceTable, ResourceUse};
use std::{
    fs,
    net::Ipv4Addr,
    sync::atomic::{AtomicUsize, Ordering},
};

#[test]
fn drag_budget_rejects_impossible_offers_before_open_and_allows_many_small_roots() {
    let paths = vec![PathBuf::from("a".repeat(64)); 12_000];
    assert!(drag_metadata_budget(&paths).is_err());
    assert!(drag_metadata_budget(&paths[..65]).is_ok());
    assert!(drag_metadata_budget(&[]).is_err());
    let name = "small.txt";
    let remaining = drag_metadata_budget(&[PathBuf::from(name)]).unwrap();
    let mut minimal = DragSelection {
        items: vec![DragFile {
            id: "a".repeat(32),
            name: name.into(),
            size: 0,
            tree_entries: Some(0),
            preview: None,
        }],
    };
    assert_eq!(
        SELECTION_METADATA_LIMIT - remaining,
        serde_json::to_vec(&minimal).unwrap().len()
    );
    minimal.items[0].tree_entries = None;
    assert!(SELECTION_METADATA_LIMIT - remaining < serde_json::to_vec(&minimal).unwrap().len());
}

#[test]
fn armed_drag_edge_tolerates_held_jitter_until_release_or_movement() {
    let armed = Point::new(-40, 50);
    assert!(should_clear_armed_edge(armed, armed, false));
    assert!(should_clear_armed_edge(armed, Point::new(-57, 50), true));
    assert!(should_clear_armed_edge(armed, Point::new(-40, 67), true));
    assert!(!should_clear_armed_edge(armed, Point::new(-56, 66), true));
}

#[test]
fn live_drag_keeps_its_seam_through_physical_jitter_but_not_across_a_local_monitor() {
    let source = Rect::new(-200, 0, 0, 200);
    let next = Rect::new(0, 100, 200, 200);
    let monitors = [source, next];
    assert_eq!(
        drag_edge_point(&monitors, source, Edge::Right, Point::new(-9, 64)),
        Some(Point::new(-1, 64))
    );
    assert_eq!(
        drag_edge_point(&monitors, source, Edge::Right, Point::new(-18, 64)),
        None
    );
    assert_eq!(
        drag_edge_point(&monitors, source, Edge::Right, Point::new(-1, 120)),
        None
    );
}

#[cfg(windows)]
#[test]
fn queued_local_escape_invalidates_only_the_arm_that_preceded_it() {
    let queue = CaptureQueue::default();
    let cancelled = CancellationToken::new();
    queue.track_armed_edge(cancelled.clone());
    assert!(queue.push(Capture::Event {
        generation: LOCAL_DRAG_GESTURE,
        captured_at: Instant::now(),
        input: Input::Key {
            key: ESCAPE_KEY,
            down: true
        },
    }));
    assert!(cancelled.is_cancelled());
    let motion_queued_before_escape = CancellationToken::new();
    queue.track_armed_edge(motion_queued_before_escape.clone());
    assert!(motion_queued_before_escape.is_cancelled());

    queue.clear();
    let next = CancellationToken::new();
    queue.track_armed_edge(next.clone());
    assert!(!next.is_cancelled());
}

#[test]
fn delayed_input_expires_on_the_receivers_clock() {
    let origin = Instant::now();
    let mut grants = InputGrants::new(origin, Duration::ZERO);
    assert!(grants.fresh(0, origin));
    let grant = grants.issue(origin + GRANT_INTERVAL);
    assert!(!grants.fresh(grant + 1, origin + GRANT_INTERVAL));
    assert!(grants.fresh(grant, origin + INPUT_FRESHNESS));
    let resumed = origin + GRANT_INTERVAL + INPUT_FRESHNESS;
    let current = grants.issue(resumed);
    assert!(!grants.fresh(grant, resumed));
    assert!(grants.fresh(current, resumed));
}

#[test]
fn fresh_input_can_complete_a_relay_round_trip_but_a_stalled_grant_expires() {
    let origin = Instant::now();
    let rtt = Duration::from_millis(800);
    let grants = InputGrants::new(origin, rtt);
    assert!(grants.fresh(0, origin + rtt));
    assert!(!grants.fresh(0, origin + rtt + INPUT_FRESHNESS));
    let slow = InputGrants::new(origin, FOCUS_TIMEOUT);
    assert!(!slow.fresh(0, origin + FOCUS_TIMEOUT));
}

fn desktop_resources(relay: &iroh_relay::server::Server) -> ResourceConfig {
    let mut resources = ResourceConfig::with_defaults(ResourceTable {
        revision: 1,
        resources: vec![Resource {
            url: format!("http://{}/", relay.http_addr().unwrap()),
            uses: [ResourceUse::DataRelay].into(),
            limitation: "local file drop test".into(),
        }],
    });
    resources.udp_direct_disabled = true;
    resources.tcp_direct_disabled = true;
    resources
}

async fn grant_drop_files(
    receiver: &NativeClient,
    sender: &NativeClient,
) -> Result<p2panda_core::Hash, ClientError> {
    let previous = receiver
        .service_rule_status(crate::service_policy::Service::Files)
        .await?
        .revision;
    receiver
        .set_service_rule(
            receiver.status().await.node.node_id,
            crate::service_policy::Service::Files,
            previous,
            crate::service_policy::ServiceRule {
                allowed: [sender.status().await.node.node_id].into(),
                ..Default::default()
            },
        )
        .await
}

async fn admitted_pair() -> Result<
    (
        tempfile::TempDir,
        iroh_relay::server::Server,
        NativeClient,
        NativeClient,
    ),
    ClientError,
> {
    let mut config = iroh_relay::server::ServerConfig::default();
    config.relay = Some(iroh_relay::server::RelayConfig::new((
        Ipv4Addr::LOCALHOST,
        0,
    )));
    let relay = iroh_relay::server::Server::spawn(config).await?;
    let resources = desktop_resources(&relay);
    let root = tempfile::tempdir()?;
    let path = root.path();
    let sender = NativeClient::create_with_resources(
        path.join("sender"),
        Ipv4Addr::LOCALHOST,
        resources.clone(),
    )
    .await?;
    sender
        .export_recovery_card_to(path.join("card"), Some("test-passphrase"))
        .await?;
    sender.acknowledge_recovery_saved().await?;
    let invitation = sender.issue_precode(now() + 300, Some(1)).await?;
    let receiver = NativeClient::join_with_resources(
        path.join("receiver"),
        &invitation,
        Ipv4Addr::LOCALHOST,
        resources,
    )
    .await?;
    assert_eq!(
        receiver.request_admission(&invitation).await?,
        crate::manual_admission::AdmissionStage::Complete
    );
    Ok((root, relay, sender, receiver))
}

#[tokio::test]
async fn released_selection_saves_all_roots_only_in_the_chosen_folder() -> Result<(), ClientError> {
    let (root, _relay, sender, receiver) = admitted_pair().await?;
    let path = root.path();
    let inbox = path.join("default");
    let target = path.join("chosen");
    fs::create_dir(&target)?;
    grant_drop_files(&receiver, &sender).await?;
    receiver.enable_files(&inbox).await?;
    sender.sync_services(receiver.address()).await?;
    let tree = path.join("资料");
    fs::create_dir_all(tree.join("empty"))?;
    for sub in ["first", "second"] {
        fs::create_dir_all(tree.join(sub))?;
        fs::write(tree.join(sub).join("same.txt"), sub)?;
    }
    let loose = path.join("note.txt");
    let second = path.join("second.txt");
    fs::write(&loose, "original selection")?;
    fs::write(&second, "second root")?;
    fs::write(target.join("note.txt"), "keep existing")?;
    let selection = OwnedFileSelection::open(vec![loose.clone(), second, tree.clone()]).await?;
    let offer = selection.drag_descriptor()?;
    assert!(offer.valid());
    let from = VerifyingKey::from_bytes(sender.address().id.as_bytes())?;
    let to = VerifyingKey::from_bytes(receiver.address().id.as_bytes())?;
    // The Windows host normally attaches this handle during installation.
    // This test starts at the file-release boundary without a desktop.
    for client in [&sender, &receiver] {
        let runtime = client.runtime();
        runtime.desktop_input.state.lock().unwrap().runtime = Arc::downgrade(&runtime);
    }
    let input = receiver.runtime().desktop_input.clone();

    // Even an admitted receiver cannot take an offer still held on the source.
    let early = input.receive_drop(from, offer.clone(), target.clone(), None)?;
    assert!(early.await?.is_err());
    assert_eq!(fs::read_dir(&target)?.count(), 1);
    sender
        .runtime()
        .desktop_input
        .state
        .lock()
        .unwrap()
        .released
        .insert(
            offer.id().to_owned(),
            ReleasedSelection {
                peer: to,
                files: selection,
                released_at: Instant::now(),
                holder: Default::default(),
            },
        );
    // Once an OLE target accepts the release, it can retain the data
    // object past the unclaimed-offer timeout before asking for bytes.
    let mut hold = connect(&receiver.runtime().resources, from).await?;
    hold.write_control(&Request::HoldDroppedFile {
        id: offer.id().to_owned(),
    })
    .await?;
    assert!(matches!(hold.read_control().await?, Reply::Holding));
    {
        let runtime = sender.runtime();
        let mut state = runtime.desktop_input.state.lock().unwrap();
        let release = state.released.get_mut(offer.id()).unwrap();
        release.released_at -= Duration::from_secs(60);
        assert!(release.held_or_recent());
    }
    assert_eq!(fs::read_dir(&target)?.count(), 1);
    let completed = input.receive_drop(from, offer.clone(), target.clone(), None)?;
    tokio::time::timeout(Duration::from_secs(30), completed)
        .await??
        .map_err(io::Error::other)?;
    assert_eq!(
        fs::read_to_string(target.join("note.txt"))?,
        "keep existing"
    );
    assert_eq!(
        fs::read_to_string(target.join("note (2).txt"))?,
        "original selection"
    );
    assert_eq!(
        fs::read_to_string(target.join("second.txt"))?,
        "second root"
    );
    assert!(target.join("资料/empty").is_dir());
    for sub in ["first", "second"] {
        assert_eq!(
            fs::read_to_string(target.join("资料").join(sub).join("same.txt"))?,
            sub
        );
        assert_eq!(fs::read_to_string(tree.join(sub).join("same.txt"))?, sub);
    }
    assert_eq!(fs::read_dir(&inbox)?.count(), 0);
    assert_eq!(fs::read_to_string(loose)?, "original selection");
    let receipt = drop_request(
        &receiver.runtime().resources,
        from,
        Request::DroppedFileResult {
            id: offer.id().to_owned(),
        },
    )
    .await?;
    assert!(matches!(receipt, Reply::DropFinished(Ok(_))));
    assert!(
        input
            .receive_drop(from, offer, target.clone(), None)?
            .await?
            .is_err()
    );
    assert_eq!(fs::read_dir(&target)?.count(), 4);
    hold.finish()?;

    #[cfg(feature = "nat-lab-test-hooks")]
    {
        use crate::file_transfer::{FileError, FileState};

        let name = "paused-after-drop.bin";
        let source = path.join(name);
        let expected: Vec<u8> = (0..8 * 1024 * 1024)
            .map(|offset| (offset % 251) as u8)
            .collect();
        fs::write(&source, &expected)?;
        let selection = OwnedFileSelection::open(vec![source]).await?;
        let offer = selection.drag_descriptor()?;
        let task = offer.id().to_owned();
        sender
            .runtime()
            .desktop_input
            .state
            .lock()
            .unwrap()
            .released
            .insert(
                task.clone(),
                ReleasedSelection {
                    peer: to,
                    files: selection,
                    released_at: Instant::now(),
                    holder: Default::default(),
                },
            );
        receiver.test_cut_file_after(name.to_owned(), 256 * 1024, true);
        let outcome = input.receive_drop(from, offer, target.clone(), None)?;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(90), outcome).await??,
            Err(FileError::Paused.to_string())
        );
        let paused = receiver
            .file_tasks()
            .into_iter()
            .find(|row| row.id == task)
            .unwrap();
        assert_eq!(paused.state, FileState::Paused);
        assert_eq!(paused.attempts, 1);
        let stage = paused.local_path.unwrap();
        assert_eq!(stage.parent(), Some(target.as_path()));
        assert_eq!(fs::read(&stage)?, expected[..paused.bytes as usize]);
        assert!(!target.join(name).exists());
        let request = || Request::DroppedFileResult { id: task.clone() };
        assert!(matches!(
            drop_request(&receiver.runtime().resources, from, request()).await?,
            Reply::DropFinished(Err(FileError::Paused)),
        ));
        let changed = path.join("changed-default");
        fs::create_dir(&changed)?;
        receiver
            .set_file_receive_folder(crate::native_client::FileReceiveFolder::ChosenDirectory(
                changed.clone(),
            ))
            .await?;
        assert_eq!(
            sender
                .file_tasks()
                .into_iter()
                .find(|row| row.id == task)
                .unwrap()
                .attempts,
            1
        );
        sender.continue_file(&task).await?;
        let reply = tokio::time::timeout(
            Duration::from_secs(45),
            drop_request(&receiver.runtime().resources, from, request()),
        )
        .await??;
        let Reply::DropFinished(Ok(receipt)) = reply else {
            panic!("resumed drop did not report its saved receipt")
        };
        let sent = sender
            .file_tasks()
            .into_iter()
            .find(|row| row.id == task)
            .unwrap();
        assert_eq!(sent.receipt.as_ref(), Some(&receipt));
        assert_eq!(sent.attempts, 2);
        assert_eq!(sent.resumed_bytes, paused.bytes);
        assert_eq!(fs::read(target.join(name))?, expected);
        assert!(!stage.exists());
        assert_eq!(fs::read_dir(&changed)?.count(), 0);
        sender.abandon_file(&task)?;
        assert!(sender.file_tasks().into_iter().all(|row| row.id != task));
        assert!(matches!(
            drop_request(&receiver.runtime().resources, from, request()).await?,
            Reply::DropFinished(Ok(saved)) if saved == receipt,
        ));
        assert_eq!(fs::read(target.join(name))?, expected);
    }

    receiver.close().await?;
    sender.close().await?;
    Ok(())
}

#[derive(Default)]
struct RecordingHost(
    Mutex<Vec<Input>>,
    Mutex<Point>,
    Mutex<Option<Vec<Rect>>>,
    Mutex<Option<PathBuf>>,
    std::sync::atomic::AtomicBool,
    Mutex<Vec<(Point, Point)>>,
    Mutex<Vec<(Input, Point)>>,
    std::sync::atomic::AtomicBool, // Simulate motion that never reaches the cursor.
    AtomicUsize,                   // Calls to clear the drag edge.
);

struct HeadlessDrop {
    callbacks: Mutex<Option<DropCallbacks>>,
    destination: Option<PathBuf>,
}

impl IncomingDrag for HeadlessDrop {
    fn activate(&mut self) -> Result<(), ClientError> {
        Ok(())
    }

    fn release(&self, _: Point, focus: &FocusStop) {
        let Some(callbacks) = focus.while_active(|| {
            self.callbacks
                .lock()
                .unwrap()
                .take()
                .expect("single button-up")
        }) else {
            return;
        };
        if let Some(directory) = self.destination.clone() {
            (callbacks.save)(directory).expect("start Files task");
        } else {
            (callbacks.discard)();
        }
    }

    fn release_pending(&self) -> bool {
        false
    }
}

#[test]
fn drag_button_up_latches_the_host_cursor_after_the_final_move() -> Result<(), ClientError> {
    #[derive(Default)]
    struct DropPoint(Mutex<Option<Point>>);

    impl IncomingDrag for DropPoint {
        fn activate(&mut self) -> Result<(), ClientError> {
            Ok(())
        }
        fn release(&self, point: Point, focus: &FocusStop) {
            let _ = focus.while_active(|| *self.0.lock().unwrap() = Some(point));
        }
        fn release_pending(&self) -> bool {
            false
        }
    }

    let host = RecordingHost::default();
    let drag = DropPoint::default();
    let focus = FocusStop::new(CancellationToken::new());
    host.place(Point::new(90, 50))?;
    host.inject(Input::Motion(Point::new(25, 4)))?;
    release_at_cursor(&host, &drag, &focus)?;
    assert_eq!(*drag.0.lock().unwrap(), Some(Point::new(99, 54)));
    focus.end(DesktopInputEndReason::PeerRevoked);
    host.place(Point::new(20, 20))?;
    release_at_cursor(&host, &drag, &focus)?;
    assert_eq!(*drag.0.lock().unwrap(), Some(Point::new(99, 54)));
    Ok(())
}

impl DesktopHost for RecordingHost {
    fn interactive(&self) -> bool {
        true
    }
    fn monitors(&self) -> io::Result<Vec<Rect>> {
        Ok(self
            .2
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| vec![Rect::new(0, 0, 100, 100)]))
    }
    fn capture(&self, _: bool) {}
    fn receive_route(&self, _: u64, _: FocusStop) -> bool {
        true
    }
    fn resume_local(&self, _: u64) {
        self.4.store(false, std::sync::atomic::Ordering::Relaxed);
    }
    fn place(&self, point: Point) -> io::Result<()> {
        *self.1.lock().unwrap() = point;
        Ok(())
    }
    fn inject(&self, input: Input) -> io::Result<()> {
        if let Input::Motion(delta) = input {
            let mut cursor = self.1.lock().unwrap();
            if self.7.load(std::sync::atomic::Ordering::Relaxed) {
                self.5.lock().unwrap().push((delta, *cursor));
                return Ok(());
            }
            let monitors = self.monitors()?;
            let next = cursor.translated(delta);
            *cursor = if monitors.iter().any(|monitor| monitor.contains(next)) {
                next
            } else {
                monitors
                    .iter()
                    .find(|monitor| monitor.contains(*cursor))
                    .unwrap()
                    .clamp(next)
            };
            self.5.lock().unwrap().push((delta, *cursor));
        } else {
            self.6.lock().unwrap().push((input, self.cursor()?));
            self.0.lock().unwrap().push(input);
        }
        Ok(())
    }
    fn release(&self, input: Input) {
        self.0.lock().unwrap().push(input);
    }
    fn cursor(&self) -> io::Result<Point> {
        Ok(*self.1.lock().unwrap())
    }
    fn route(&self, _: u64, _: FocusStop, dragging: bool) -> bool {
        self.4.store(dragging, std::sync::atomic::Ordering::Relaxed);
        true
    }
    fn held_input(&self) -> (Instant, HeldInput) {
        (
            Instant::now(),
            HeldInput {
                dragging: self.4.load(std::sync::atomic::Ordering::Relaxed),
                ..HeldInput::default()
            },
        )
    }
}

impl DesktopDragHost for RecordingHost {
    fn prepare_drop(
        &self,
        _: DragSelection,
        _: CancellationToken,
        callbacks: DropCallbacks,
    ) -> PrepareDrop {
        let destination = self.3.lock().unwrap().clone();
        Box::pin(async move {
            Ok(Box::new(HeadlessDrop {
                callbacks: Mutex::new(Some(callbacks)),
                destination,
            }) as Box<dyn IncomingDrag>)
        })
    }

    #[cfg(windows)]
    fn arm_drag_edge(&self, _: Point, _: Point) {
        unreachable!()
    }

    fn clear_drag_edge(&self) {
        self.8.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn only_outgoing_focus_end_clears_the_drag_edge() -> Result<(), ClientError> {
    let directory = tempfile::tempdir()?;
    let owner = NativeDesktopInput::open(directory.path().join("input.json"))?;
    let drag_host = Arc::new(RecordingHost::default());
    owner.set_drag_host(Some(drag_host.clone()));
    let peer = p2panda_core::SigningKey::from_bytes(&[7; 32]).verifying_key();

    for (direction, expected_clears) in [(Direction::Incoming, 0), (Direction::Outgoing, 1)] {
        let mut state = owner.state.lock().unwrap();
        state.focus = Some(Focus {
            generation: 1,
            peer,
            direction,
            established: true,
            stop: FocusStop::new(owner.stop.child_token()),
            pressed: HeldInput::default(),
            dragging: true,
        });
        assert!(NativeDesktopInput::end_focus(
            state,
            DesktopInputEndReason::ForceReleased
        ));
        assert_eq!(drag_host.8.load(Ordering::Relaxed), expected_clears);
    }
    Ok(())
}

fn connected_streams() -> (DataStream, DataStream) {
    let (a, mut a_out, mut a_in) = DataStream::local(8192);
    let (b, mut b_out, mut b_in) = DataStream::local(8192);
    tokio::spawn(async move { tokio::io::copy(&mut a_out, &mut b_in).await });
    tokio::spawn(async move { tokio::io::copy(&mut b_out, &mut a_in).await });
    (a, b)
}

#[test]
fn inset_edge_stays_attached_after_display_width_changes() -> Result<(), ClientError> {
    let a = p2panda_core::SigningKey::from_bytes(&[1; 32]).verifying_key();
    let b = p2panda_core::SigningKey::from_bytes(&[2; 32]).verifying_key();
    let target = vec![Rect::new(0, 0, 100, 50)];
    let layout = Arrangement::new(vec![
        Placement {
            node: a,
            offset: Point::default(),
            monitors: vec![Rect::new(0, 0, 80, 100), Rect::new(80, 0, 130, 50)],
        },
        Placement {
            node: b,
            offset: Point::new(80, 50),
            monitors: target.clone(),
        },
    ])?;
    let live = vec![Rect::new(0, 0, 100, 100), Rect::new(100, 0, 150, 50)];
    for (from, to, edge, point, source_screens, target_screens, expected) in [
        (
            a,
            b,
            Edge::Right,
            Point::new(99, 75),
            live.clone(),
            target.clone(),
            Point::new(1, 25),
        ),
        (
            b,
            a,
            Edge::Left,
            Point::new(0, 25),
            target,
            live,
            Point::new(98, 75),
        ),
    ] {
        assert!(layout.shares_side(from, to, edge));
        let approach = Approach {
            desktop: from,
            edge,
            point,
            monitors: source_screens,
        };
        let projected = approach.project(&layout, to, target_screens).unwrap();
        let crossing = approach.crossing(&projected).unwrap();
        assert_eq!(
            projected.landing(to, from, crossing.edge, crossing.position),
            Some(expected)
        );
    }
    Ok(())
}

#[tokio::test]
async fn prepared_handoff_waits_for_commit_and_uses_the_final_edge_point() -> Result<(), ClientError>
{
    let directory = tempfile::tempdir()?;
    let owner = NativeDesktopInput::open(directory.path().join("input.json"))?;
    let a = p2panda_core::SigningKey::from_bytes(&[7; 32]).verifying_key();
    let b = p2panda_core::SigningKey::from_bytes(&[8; 32]).verifying_key();
    let old = Rect::new(0, 0, 80, 100);
    let current = Rect::new(0, 0, 200, 100);
    let target = Rect::new(0, 0, 100, 100);
    let saved = Arrangement::new(vec![
        Placement {
            node: a,
            offset: Point::default(),
            monitors: vec![old],
        },
        Placement {
            node: b,
            offset: Point::new(80, 0),
            monitors: vec![target],
        },
    ])?;
    let approach = Approach {
        desktop: a,
        edge: Edge::Right,
        point: Point::new(199, 20),
        monitors: vec![current],
    };
    assert!(approach.crossing(&saved).is_none());
    let arrangement = approach.project(&saved, b, vec![target]).unwrap();
    let start = Point::new(63, 7);
    for (commit, resized, fast) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        (true, false, true),
        (true, true, true),
    ] {
        let host = Arc::new(RecordingHost::default());
        {
            let mut state = owner.state.lock().unwrap();
            state.host = Some(host.clone());
            state.drag_host = Some(host.clone());
        }
        host.place(start)?;
        let focus = 7;
        let stop = FocusStop::new(CancellationToken::new());
        owner.state.lock().unwrap().focus = Some(Focus {
            generation: focus,
            peer: a,
            direction: Direction::Incoming,
            established: false,
            stop: stop.clone(),
            pressed: HeldInput::default(),
            dragging: false,
        });
        let lease = Lease {
            owner: owner.clone(),
            host: host.clone(),
            drag_host: Some(host.clone()),
            generation: focus,
            local: b,
            peer: a,
            stop,
            layout: SavedLayout {
                revision: 1,
                author: a,
                arrangement: saved.clone(),
            },
            arrangement: arrangement.clone(),
        };
        let (remote, local) = connected_streams();
        let receiver = tokio::spawn(lease.receive(
            (local, None),
            1,
            Point::new(1, 20),
            Some(approach.clone()),
            None,
        ));
        let (mut send, mut recv) = remote.split();
        assert!(matches!(
            recv.read_control::<Reply>().await?,
            Reply::Accepted {
                monitors: Some(_),
                prepared: true,
                ..
            }
        ));
        if !fast {
            send.write_control(&Event::Begin { focus }).await?;
            assert!(matches!(read(&mut recv).await?, Event::Ready { focus: 7 }));
        }
        assert_eq!(host.cursor()?, start);
        assert!(
            !owner
                .state
                .lock()
                .unwrap()
                .focus
                .as_ref()
                .unwrap()
                .established
        );
        if commit {
            if resized {
                *host.2.lock().unwrap() = Some(vec![Rect::new(0, 0, 120, 100)]);
            }
            send.write_control(&Event::Commit {
                focus,
                point: Point::new(199, 60),
            })
            .await?;
            let result = tokio::time::timeout(Duration::from_secs(1), read(&mut recv)).await??;
            if resized {
                assert!(matches!(
                    result,
                    Event::Aborted {
                        focus: 7,
                        issue: DesktopInputIssue::DisplayChanged,
                        motion_blocked: false,
                    }
                ));
                assert_eq!(host.cursor()?, start);
                let error = receiver.await?.unwrap_err();
                assert_eq!(handoff_issue(&error), DesktopInputIssue::DisplayChanged);
            } else {
                let Event::Grant { grant, .. } = result else {
                    panic!("expected an active focus grant")
                };
                assert_eq!(host.cursor()?, Point::new(1, 60));
                let toward_source = Input::Motion(Point::new(-10, 0));
                for (index, input) in [
                    Input::Button {
                        button: Button::Left,
                        down: true,
                    },
                    toward_source,
                    Input::Button {
                        button: Button::Left,
                        down: false,
                    },
                    toward_source,
                ]
                .into_iter()
                .enumerate()
                {
                    send.write_control(&Event::Ordered {
                        motion_fence: None,
                        focus,
                        grant,
                        sequence: index as u64 + 1,
                        input,
                    })
                    .await?;
                }
                loop {
                    if matches!(read(&mut recv).await?, Event::Edge { focus: 7, .. }) {
                        break;
                    }
                }
                assert_eq!(
                    *host.0.lock().unwrap(),
                    [
                        Input::Button {
                            button: Button::Left,
                            down: true
                        },
                        Input::Button {
                            button: Button::Left,
                            down: false
                        },
                    ]
                );
                receiver.await??;
                assert_eq!(
                    *host.5.lock().unwrap(),
                    [(Point::new(-10, 0), Point::new(0, 60)); 2],
                    "both attempts used relative injection; releasing the button allowed the return"
                );
            }
        } else {
            send.finish()?;
            receiver.await??;
            assert_eq!(host.cursor()?, start);
        }
    }
    Ok(())
}

#[tokio::test]
async fn middle_screen_stays_active_until_it_can_yield_at_the_current_edge()
-> Result<(), ClientError> {
    let directory = tempfile::tempdir()?;
    let owner = NativeDesktopInput::open(directory.path().join("input.json"))?;
    let [a, b, c] =
        [1, 2, 3].map(|seed| p2panda_core::SigningKey::from_bytes(&[seed; 32]).verifying_key());
    let host = Arc::new(RecordingHost::default());
    {
        let mut state = owner.state.lock().unwrap();
        state.host = Some(host.clone());
        state.drag_host = Some(host.clone());
    }
    let monitors = host.monitors()?;
    let saved = Arrangement::new(vec![
        Placement {
            node: a,
            offset: Point::default(),
            monitors: monitors.clone(),
        },
        Placement {
            node: b,
            offset: Point::new(100, 0),
            monitors: monitors.clone(),
        },
        Placement {
            node: c,
            offset: Point::new(200, 40),
            monitors: monitors.clone(),
        },
    ])?;
    let approach = Approach {
        desktop: a,
        edge: Edge::Right,
        point: Point::new(99, 60),
        monitors: monitors.clone(),
    };
    let focus = 7;
    let stop = FocusStop::new(CancellationToken::new());
    owner.state.lock().unwrap().focus = Some(Focus {
        generation: focus,
        peer: a,
        direction: Direction::Incoming,
        established: false,
        stop: stop.clone(),
        pressed: HeldInput::default(),
        dragging: false,
    });
    let lease = Lease {
        owner: owner.clone(),
        host: host.clone(),
        drag_host: Some(host.clone()),
        generation: focus,
        local: b,
        peer: a,
        stop,
        layout: SavedLayout {
            revision: 1,
            author: a,
            arrangement: saved.clone(),
        },
        arrangement: approach.project(&saved, b, monitors.clone()).unwrap(),
    };
    let (remote, local) = connected_streams();
    let at = approach.point;
    let receiver =
        tokio::spawn(lease.receive((local, None), 1, Point::new(1, 60), Some(approach), None));
    let (mut send, mut recv) = remote.split();
    assert!(matches!(
        recv.read_control::<Reply>().await?,
        Reply::Accepted { .. }
    ));
    send.write_control(&Event::Begin { focus }).await?;
    assert!(matches!(read(&mut recv).await?, Event::Ready { .. }));
    send.write_control(&Event::Commit { focus, point: at })
        .await?;
    send.write_control(&Event::Ordered {
        motion_fence: None,
        focus,
        grant: 0,
        sequence: 1,
        input: Input::Motion(Point::new(130, 0)),
    })
    .await?;
    assert!(matches!(
        read(&mut recv).await?,
        Event::Boundary { approach: Some(edge), .. } if edge.point == Point::new(99, 60)
    ));
    for (screen, expected) in [
        (vec![Rect::new(0, 0, 100, 10)], None),
        (monitors, Some(Point::new(99, 65))),
    ] {
        if expected.is_some() {
            host.place(Point::new(99, 65))?;
        }
        send.write_control(&Event::Yield {
            focus,
            target: c,
            edge: Edge::Right,
            monitors: screen,
        })
        .await?;
        loop {
            if let Event::Released { point, .. } = read(&mut recv).await? {
                assert_eq!(point, expected);
                break;
            }
        }
        if expected.is_none() {
            assert!(
                owner
                    .state
                    .lock()
                    .unwrap()
                    .focus
                    .as_ref()
                    .unwrap()
                    .established
            );
        }
    }
    receiver.await??;
    assert!(owner.state.lock().unwrap().focus.is_none());
    Ok(())
}

#[tokio::test]
async fn capture_merges_only_consecutive_motion_and_marks_discrete_overflow() {
    let queue = CaptureQueue::default();
    let now = Instant::now();
    let gesture = |input| Capture::Event {
        generation: 3,
        captured_at: now,
        input,
    };
    let down = Input::Button {
        button: Button::Left,
        down: true,
    };
    for input in [
        Input::Motion(Point::new(2, 0)),
        Input::Motion(Point::new(3, 0)),
        down,
        Input::Motion(Point::new(7, 0)),
    ] {
        assert!(queue.push(gesture(input)));
    }
    let Capture::Event {
        generation,
        input: Input::Motion(first),
        ..
    } = queue.recv().await
    else {
        panic!("expected first motion");
    };
    assert_eq!(queue.drain_motion(generation, first), (Point::new(5, 0), 1));
    assert!(matches!(queue.recv().await, Capture::Event { input, .. } if input == down));
    assert!(matches!(
        queue.recv().await,
        Capture::Event { input: Input::Motion(delta), .. } if delta == Point::new(7, 0)
    ));
    assert_eq!(
        queue.drain_motion(3, Point::new(7, 0)),
        (Point::new(7, 0), 0)
    );

    assert!(queue.push(gesture(Input::Motion(Point::new(1, 0)))));
    for _ in 0..255 {
        assert!(queue.push(gesture(down)));
    }
    let up = Input::Button {
        button: Button::Left,
        down: false,
    };
    assert!(queue.push(gesture(up)));
    assert!(!queue.overflowed(3));
    assert!(queue.push(gesture(Input::Motion(Point::new(1, 0)))));
    assert!(!queue.push(gesture(down)));
    assert!(queue.overflowed(3));
    for expected in std::iter::repeat_n(down, 255).chain([up]) {
        assert!(matches!(queue.recv().await, Capture::Event { input, .. } if input == expected));
    }
}

#[tokio::test]
async fn pause_preserves_shift_discards_click_and_releases_on_timeout() -> Result<(), ClientError> {
    let directory = tempfile::tempdir()?;
    let owner = NativeDesktopInput::open(directory.path().join("input.json"))?;
    let host = Arc::new(RecordingHost::default());
    {
        let mut state = owner.state.lock().unwrap();
        state.host = Some(host.clone());
        state.drag_host = Some(host.clone());
    }
    let local = p2panda_core::SigningKey::from_bytes(&[1; 32]).verifying_key();
    let peer = p2panda_core::SigningKey::from_bytes(&[2; 32]).verifying_key();
    let stop = FocusStop::new(CancellationToken::new());
    let focus = 7;
    owner.state.lock().unwrap().focus = Some(Focus {
        generation: focus,
        peer,
        direction: Direction::Incoming,
        established: false,
        stop: stop.clone(),
        pressed: HeldInput::default(),
        dragging: false,
    });
    let arrangement = Arrangement::new(vec![
        Placement {
            node: local,
            monitors: host.monitors()?,
            offset: Point::default(),
        },
        Placement {
            node: peer,
            monitors: host.monitors()?,
            offset: Point::new(100, 0),
        },
    ])?;
    let lease = Lease {
        owner: owner.clone(),
        host: host.clone(),
        drag_host: Some(host.clone()),
        generation: focus,
        local,
        peer,
        stop,
        layout: SavedLayout {
            revision: 1,
            author: peer,
            arrangement: arrangement.clone(),
        },
        arrangement,
    };
    let (a, b) = connected_streams();
    let receiver = tokio::spawn(lease.receive((b, None), 1, Point::new(5, 5), None, None));
    let (mut send, mut recv) = a.split();
    assert!(matches!(
        recv.read_control::<Reply>().await?,
        Reply::Accepted { focus: 7, .. }
    ));
    send.write_control(&Event::Begin { focus }).await?;
    assert!(matches!(read(&mut recv).await?, Event::Ready { focus: 7 }));
    let shift = PhysicalKey {
        page: 7,
        usage: 0xe1,
    };
    let shift_down = Input::Key {
        key: shift,
        down: true,
    };
    send.write_control(&Event::Ordered {
        motion_fence: None,
        focus,
        grant: 0,
        sequence: 1,
        input: shift_down,
    })
    .await?;
    // Stop acknowledging grants while a button-down waits on the old stream.
    tokio::time::sleep(INPUT_FRESHNESS + Duration::from_millis(50)).await;
    let click = Input::Button {
        button: Button::Left,
        down: true,
    };
    send.write_control(&Event::Ordered {
        motion_fence: None,
        focus,
        grant: 0,
        sequence: 2,
        input: click,
    })
    .await?;
    let grant = loop {
        if let Event::Grant {
            grant,
            resync: true,
            ..
        } = read(&mut recv).await?
        {
            break grant;
        }
    };
    // The physical Shift is still held; the old click has come and gone.
    send.write_control(&Event::Resume {
        motion_epoch: None,
        focus,
        grant,
        sequence: 3,
        held: HeldInput {
            keys: [shift].into(),
            ..Default::default()
        },
    })
    .await?;
    let wheel = Input::Wheel {
        horizontal: false,
        delta: 120,
    };
    send.write_control(&Event::Ordered {
        motion_fence: None,
        focus,
        grant,
        sequence: 3,
        input: wheel,
    })
    .await?;
    tokio::time::timeout(FOCUS_TIMEOUT + Duration::from_secs(1), receiver).await???;
    assert_eq!(
        *host.0.lock().unwrap(),
        [
            shift_down,
            wheel,
            Input::Key {
                key: shift,
                down: false
            }
        ]
    );
    assert!(owner.state.lock().unwrap().focus.is_none());
    Ok(())
}

struct DesktopPair {
    _relay: iroh_relay::server::Server,
    directory: tempfile::TempDir,
    sender: NativeClient,
    receiver: NativeClient,
    source: Arc<RecordingHost>,
    target: Arc<RecordingHost>,
    layout: SavedLayout,
    approach: Approach,
    to: VerifyingKey,
}

impl DesktopPair {
    async fn new() -> Result<Self, ClientError> {
        let (directory, relay, sender, receiver) = admitted_pair().await?;
        let from = VerifyingKey::from_bytes(sender.address().id.as_bytes())?;
        let to = VerifyingKey::from_bytes(receiver.address().id.as_bytes())?;
        let source = Arc::new(RecordingHost::default());
        let target = Arc::new(RecordingHost::default());
        for (client, host, peer) in [(&sender, &source, to), (&receiver, &target, from)] {
            let runtime = client.runtime();
            {
                let mut state = runtime.desktop_input.state.lock().unwrap();
                state.host = Some(host.clone());
                state.drag_host = Some(host.clone());
                state.runtime = Arc::downgrade(&runtime);
            }
            client.set_desktop_input_enabled(true).await?;
            client.set_desktop_input_permission(peer, true).await?;
        }
        sender.sync_services(receiver.address()).await?;
        receiver.sync_services(sender.address()).await?;
        sender.arrange_desktop_input(to, Edge::Right, 0).await?;
        let layout = sender
            .runtime()
            .desktop_input
            .state
            .lock()
            .unwrap()
            .settings
            .layout
            .clone()
            .unwrap();
        let reply = drop_request(
            &sender.runtime().resources,
            to,
            Request::Arrange(layout.clone()),
        )
        .await?;
        assert!(matches!(reply, Reply::Arranged));
        let geometry = Approach {
            desktop: from,
            edge: Edge::Right,
            point: Point::new(99, 50),
            monitors: source.monitors()?,
        };
        target.place(Point::new(65, 20))?;
        Ok(Self {
            _relay: relay,
            directory,
            sender,
            receiver,
            source,
            target,
            layout,
            approach: geometry,
            to,
        })
    }

    async fn start_control(&self) -> Result<(CaptureQueueHandle, ControlTask), ClientError> {
        self.cross(None).await
    }

    async fn cross(
        &self,
        file: Option<OwnedFileSelection>,
    ) -> Result<(CaptureQueueHandle, ControlTask), ClientError> {
        let runtime = self.sender.runtime();
        let lease = runtime
            .desktop_input
            .reserve(self.to, Direction::Outgoing)?;
        let generation = lease.generation;
        let queue = Arc::new(CaptureQueue::default());
        let captured = queue.clone();
        let approach = self.approach.clone();
        self.source.place(approach.point)?;
        let task = tokio::spawn(async move {
            lease
                .control(
                    &runtime.resources,
                    approach,
                    &captured,
                    file.map(|files| (files, CancellationToken::new())),
                )
                .await
        });
        until(|| self.receiver.desktop_input_status().controlled_by == Some(self.approach.desktop))
            .await;
        Ok((CaptureQueueHandle { queue, generation }, task))
    }

    async fn close(self) -> Result<(), ClientError> {
        self.receiver.close().await?;
        self.sender.close().await?;
        Ok(())
    }
}

type ControlTask = tokio::task::JoinHandle<Result<(), ClientError>>;

struct CaptureQueueHandle {
    queue: Arc<CaptureQueue>,
    generation: u64,
}

impl CaptureQueueHandle {
    fn send(&self, input: Input) {
        assert!(self.queue.push(Capture::Event {
            generation: self.generation,
            captured_at: Instant::now(),
            input,
        }));
    }
}

async fn until(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(8), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("desktop input state did not converge");
}

#[test]
fn relative_edge_uses_the_observed_cursor_and_skips_internal_monitor_boundaries() {
    let monitors = [Rect::new(0, 0, 100, 100), Rect::new(100, 0, 200, 100)];
    let right = |before, after, dx| {
        relative_edge(
            &monitors,
            Point::new(before, 50),
            Point::new(after, 50),
            Point::new(dx, 0),
        )
    };
    assert_eq!(right(97, 99, 5), None); // adjacent local monitor
    assert_eq!(right(193, 195, 10), None); // pointer speed kept it short
    assert_eq!(right(192, 199, 3), Some(Edge::Right)); // acceleration reached the seam
    assert_eq!(right(199, 199, 1), Some(Edge::Right)); // pushing into the clamp
    assert_eq!(right(199, 197, -2), None);
}

#[tokio::test]
async fn admitted_motion_stall_returns_control_but_movement_and_clamping_do_not()
-> Result<(), ClientError> {
    let pair = DesktopPair::new().await?;
    let (active, task) = pair.start_control().await?;
    for input in pressed_inputs(true) {
        active.send(input);
    }
    until(|| pair.target.0.lock().unwrap().len() == 3).await;

    let mut batches = 0;
    for (start, moves, blocked) in [
        (Point::new(50, 50), true, false),
        (Point::new(99, 50), false, false),
        (Point::new(50, 50), false, true),
    ] {
        pair.target.place(start)?;
        pair.target
            .7
            .store(blocked, std::sync::atomic::Ordering::Relaxed);
        let mut expected = start;
        // Each phase has enough batches, distance and time to trip the detector
        // if the motion in that phase is mistaken for a stall.
        for batch in 0..7 {
            let dx = if moves && batch % 2 == 1 { -14 } else { 14 };
            if moves {
                expected.x += dx;
            }
            active.send(Input::Motion(Point::new(dx, 0)));
            batches += 1;
            until(|| {
                pair.target.5.lock().unwrap().len() == batches
                    || pair.receiver.desktop_input_status().controlled_by.is_none()
            })
            .await;
            assert_eq!(pair.target.cursor()?, expected);
            if blocked && pair.receiver.desktop_input_status().controlled_by.is_none() {
                break;
            }
            if !blocked {
                assert_eq!(
                    pair.receiver.desktop_input_status().controlled_by,
                    Some(pair.approach.desktop)
                );
            }
            tokio::time::sleep(Duration::from_millis(35)).await;
        }
    }

    tokio::time::timeout(GRANT_INTERVAL * 2, task).await???;
    let sender = pair.sender.desktop_input_status();
    let receiver = pair.receiver.desktop_input_status();
    assert_eq!(sender.controlling, None);
    assert_eq!(receiver.controlled_by, None);
    assert_eq!(
        sender.last_reason,
        Some(DesktopInputEndReason::MotionBlocked)
    );
    assert_eq!(receiver.last_reason, sender.last_reason);
    assert_released(&pair.target);
    pair.close().await
}

#[tokio::test]
async fn admitted_motion_uses_quic_datagrams_and_orders_reliable_click() -> Result<(), ClientError>
{
    let pair = DesktopPair::new().await?;
    let runtime = pair.sender.runtime();
    let cancel = CancellationToken::new();
    let PreparedFocus {
        mut send,
        mut recv,
        focus,
        datagrams,
        ..
    } = prepare_focus(
        &runtime.resources,
        pair.to,
        19,
        &pair.layout,
        pair.approach.clone(),
        None,
        &cancel,
    )
    .await?;
    drop(runtime);
    let Some(sender) = datagrams else {
        panic!("QUIC motion was not negotiated")
    };
    let mut motion = MotionTx::new(Some(sender));
    write(
        &mut send,
        &Event::Commit {
            focus,
            point: pair.approach.point,
        },
        &cancel,
    )
    .await?;
    until(|| pair.receiver.desktop_input_status().controlled_by == Some(pair.approach.desktop))
        .await;
    let landing = pair.target.cursor()?;
    let delta = Point::new(8, 2);
    futures_util::FutureExt::now_or_never(motion.send_motion(
        &mut send,
        (focus, 0),
        delta,
        &cancel,
    ))
    .expect("datagram send must not wait on a timer")?;
    assert_eq!(motion.transport(), "datagram");
    // Nothing was written to the stream: the admitted receiver can only
    // observe this move through its member connection's DI demultiplexer.
    until(|| !pair.target.5.lock().unwrap().is_empty()).await;
    assert_eq!(
        pair.target.5.lock().unwrap()[0],
        (delta, landing.translated(delta))
    );

    let button = Input::Button {
        button: Button::Left,
        down: true,
    };
    let before_click = Point::new(3, -1);
    let grant = loop {
        if let Event::Grant { grant, .. } =
            tokio::time::timeout(GRANT_INTERVAL * 2, read(&mut recv)).await??
        {
            break grant;
        }
    };
    motion
        .send_motion(&mut send, (focus, grant), before_click, &cancel)
        .await?;
    motion
        .discrete(&mut send, (focus, grant), button, &cancel)
        .await?;
    until(|| !pair.target.6.lock().unwrap().is_empty()).await;
    assert_eq!(
        pair.target.6.lock().unwrap()[0],
        (button, landing.translated(delta).translated(before_click))
    );
    notify_leave(&mut send, focus).await;
    until(|| pair.receiver.desktop_input_status().controlled_by.is_none()).await;
    assert_eq!(
        pair.target.0.lock().unwrap()[..],
        [
            button,
            Input::Key {
                key: ESCAPE_KEY,
                down: true
            },
            Input::Key {
                key: ESCAPE_KEY,
                down: false
            },
            Input::Button {
                button: Button::Left,
                down: false
            },
        ]
    );
    pair.close().await
}

fn pressed_inputs(down: bool) -> [Input; 3] {
    [
        Input::Key {
            key: PhysicalKey {
                page: 7,
                usage: 0xe1,
            },
            down,
        },
        Input::Key {
            key: PhysicalKey {
                page: 7,
                usage: 0x04,
            },
            down,
        },
        Input::Button {
            button: Button::Left,
            down,
        },
    ]
}

fn assert_released(host: &RecordingHost) {
    let events = std::mem::take(&mut *host.0.lock().unwrap());
    assert_eq!(events[..3], pressed_inputs(true));
    let up = pressed_inputs(false);
    assert_eq!(
        events[3..],
        [
            Input::Key {
                key: PhysicalKey {
                    page: 7,
                    usage: 0x29,
                },
                down: true,
            },
            Input::Key {
                key: PhysicalKey {
                    page: 7,
                    usage: 0x29,
                },
                down: false,
            },
            up[2],
            up[1],
            up[0],
        ]
    );
}

#[tokio::test]
async fn admitted_duplicate_inbound_standby_replaces_the_old_stream() -> Result<(), ClientError> {
    let pair = DesktopPair::new().await?;
    let resources = pair.sender.runtime().resources.clone();
    let receiver = pair.receiver.runtime().desktop_input.clone();
    let request = Request::Standby {
        layout: pair.layout.version(),
        quiet: false,
    };
    let mut first = connect(&resources, pair.to).await?;
    first.write_control(&request).await?;
    assert!(matches!(first.read_control().await?, Reply::Standby));
    let mut second = connect(&resources, pair.to).await?;
    second.write_control(&request).await?;
    assert!(matches!(second.read_control().await?, Reply::Standby));
    assert!(
        tokio::time::timeout(STANDBY_INTERVAL, first.read_control::<()>())
            .await?
            .is_err(),
        "the superseded stream should close without waiting for its ping timeout"
    );
    assert!(
        receiver
            .state
            .lock()
            .unwrap()
            .inbound_standby
            .contains_key(&pair.approach.desktop)
    );
    second.write_control(&()).await?;
    second.read_control::<()>().await?;
    second.finish()?;
    until(|| receiver.state.lock().unwrap().inbound_standby.is_empty()).await;
    drop((first, second, resources, receiver));
    pair.close().await
}

#[tokio::test]
async fn admitted_ack_timeout_and_disconnect_release_modifier_key_and_button()
-> Result<(), ClientError> {
    let pair = DesktopPair::new().await?;
    use DesktopInputEndReason::*;
    for reason in [AckTimeout, Disconnected] {
        let runtime = pair.sender.runtime();
        let cancel = CancellationToken::new();
        let PreparedFocus {
            mut send,
            recv,
            focus,
            ..
        } = prepare_focus(
            &runtime.resources,
            pair.to,
            19,
            &pair.layout,
            pair.approach.clone(),
            None,
            &cancel,
        )
        .await?;
        write(
            &mut send,
            &Event::Commit {
                focus,
                point: pair.approach.point,
            },
            &cancel,
        )
        .await?;
        for (index, input) in pressed_inputs(true).into_iter().enumerate() {
            write(
                &mut send,
                &Event::Ordered {
                    motion_fence: None,
                    focus,
                    grant: 0,
                    sequence: index as u64 + 1,
                    input,
                },
                &cancel,
            )
            .await?;
        }
        until(|| pair.target.0.lock().unwrap().len() == 3).await;
        if reason == Disconnected {
            send.cancel();
        }
        until(|| pair.receiver.desktop_input_status().last_reason == Some(reason)).await;
        assert_eq!(pair.receiver.desktop_input_status().controlled_by, None);
        assert_released(&pair.target);
        drop(recv);
    }
    pair.close().await
}

#[tokio::test]
async fn admitted_member_connection_loss_rebuilds_standby_without_focus() -> Result<(), ClientError>
{
    let pair = DesktopPair::new().await?;
    let runtime = pair.sender.runtime();
    let owner = runtime.desktop_input.clone();
    owner.tasks.lock().unwrap().push(tokio::spawn(
        owner.clone().maintain_standby(runtime.resources.clone()),
    ));
    until(|| {
        pair.sender
            .desktop_input_status()
            .standby
            .contains(&pair.to)
    })
    .await;
    let (active, task) = pair.start_control().await?;
    active.send(pressed_inputs(true)[1]);
    until(|| pair.target.0.lock().unwrap().len() == 1).await;

    let (fusion, _) = runtime.resources.member_fusion.as_ref().unwrap();
    let original = fusion
        .selected_connection(pair.receiver.address().id)
        .unwrap();
    original
        .connection()
        .close(72u32.into(), b"desktop input recovery fixture");
    let _ = tokio::time::timeout(Duration::from_secs(8), task).await??;
    until(|| {
        pair.receiver.desktop_input_status().last_reason
            == Some(DesktopInputEndReason::Disconnected)
    })
    .await;
    let pointer_after_loss = pair.target.cursor()?;
    until(|| {
        fusion
            .selected_connection(pair.receiver.address().id)
            .is_some_and(|new| new.stable_id() != original.stable_id())
            && pair
                .sender
                .desktop_input_status()
                .standby
                .contains(&pair.to)
    })
    .await;
    assert_eq!(pair.sender.desktop_input_status().controlling, None);
    assert_eq!(pair.receiver.desktop_input_status().controlled_by, None);
    assert_eq!(pair.target.cursor()?, pointer_after_loss);
    assert_eq!(
        *pair.target.0.lock().unwrap(),
        [pressed_inputs(true)[1], pressed_inputs(false)[1]]
    );

    // Cut the idle standby's member stream as well; no input is generated.
    let standby = fusion
        .selected_connection(pair.receiver.address().id)
        .unwrap();
    standby
        .connection()
        .close(73u32.into(), b"standby recovery fixture");
    until(|| {
        fusion
            .selected_connection(pair.receiver.address().id)
            .is_some_and(|new| new.stable_id() != standby.stable_id())
            && pair
                .sender
                .desktop_input_status()
                .standby
                .contains(&pair.to)
    })
    .await;
    assert_eq!(pair.receiver.desktop_input_status().controlled_by, None);
    assert_eq!(pair.target.cursor()?, pointer_after_loss);
    let (_, task) = pair.start_control().await?;
    assert!(pair.sender.force_release_desktop_input());
    task.await??;
    drop(runtime);
    pair.close().await
}

fn hold_layout_sync(
    owner: &NativeDesktopInput,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, resume) = std::sync::mpsc::channel();
    *owner.before_layout_sync.lock().unwrap() = Some(Box::new(move || {
        let _ = entered.send(());
        resume
            .recv_timeout(Duration::from_secs(8))
            .expect("layout sync not released");
    }));
    (waiting, release)
}

#[tokio::test]
async fn slow_layout_sync_allows_force_release_and_serializes_newer_revision()
-> Result<(), ClientError> {
    let pair = DesktopPair::new().await?;
    let owner = pair.receiver.runtime().desktop_input.clone();
    let peer = pair.approach.desktop;
    let lease = owner.reserve(peer, Direction::Incoming)?;
    let (waiting, release) = hold_layout_sync(&owner);
    let mut next = pair.layout.clone();
    next.revision += 1;
    let first = tokio::spawn({
        let input = owner.clone();
        let layout = next.clone();
        async move { input.accept_layout(peer, layout).await }
    });
    waiting.await?;
    assert!(!first.is_finished());
    assert_eq!(owner.status().layout_version, Some(pair.layout.version()));
    assert!(pair.receiver.force_release_desktop_input());
    assert_eq!(
        lease.stop.reason(),
        Some(DesktopInputEndReason::ForceReleased)
    );
    drop(lease);
    next.revision += 1;
    let newer = owner.accept_layout(peer, next.clone());
    tokio::pin!(newer);
    assert!(futures_util::poll!(&mut newer).is_pending());
    release.send(())?;
    assert!(matches!(first.await??, Reply::Arranged));
    assert!(matches!(newer.await?, Reply::Arranged));
    let disk: Settings = serde_json::from_slice(&fs::read(&owner.path)?)?;
    assert_eq!(disk.layout.unwrap().version(), next.version());
    assert_eq!(owner.status().layout_version, Some(next.version()));
    pair.close().await
}

#[tokio::test]
async fn stalled_first_layout_delivery_does_not_delay_last_peer() -> Result<(), ClientError> {
    let pair = DesktopPair::new().await?;
    let invite = pair.sender.issue_precode(now() + 300, Some(1)).await?;
    let third = NativeClient::join_with_resources(
        pair.directory.path().join("third-desktop"),
        &invite,
        Ipv4Addr::LOCALHOST,
        desktop_resources(&pair._relay),
    )
    .await?;
    assert_eq!(
        third.request_admission(&invite).await?,
        crate::manual_admission::AdmissionStage::Complete
    );
    let other = VerifyingKey::from_bytes(third.address().id.as_bytes())?;
    let third_host = third.runtime().desktop_input.clone();
    third_host.attach_test_host(Arc::new(RecordingHost::default()));
    pair.receiver.sync_services(pair.sender.address()).await?;
    third.sync_services(pair.sender.address()).await?;
    let laptop = pair.receiver.runtime().desktop_input.clone();
    let (slow, fast, fast_peer) = if pair.to < other {
        (laptop, third_host, other)
    } else {
        (third_host, laptop, pair.to)
    };
    let (waiting, release) = hold_layout_sync(&slow);
    let mut placements = pair.layout.arrangement.placements().to_vec();
    placements.push(Placement {
        node: other,
        offset: Point::new(200, 0),
        monitors: pair.approach.monitors.clone(),
    });
    let runtime = pair.sender.runtime();
    let owner = &runtime.desktop_input;
    let version = owner
        .save_arrangement(
            &runtime.resources,
            Some(pair.layout.version()),
            Arrangement::new(placements)?,
        )
        .await?;
    owner.tasks.lock().unwrap().push(tokio::spawn(
        owner.clone().maintain_layout(Arc::downgrade(&runtime)),
    ));
    tokio::time::timeout(FOCUS_TIMEOUT, waiting).await??;
    tokio::time::timeout(
        FOCUS_TIMEOUT,
        until(|| owner.state.lock().unwrap().layout_acks.contains(&fast_peer)),
    )
    .await?;
    assert_eq!(fast.status().layout_version, Some(version));
    assert_ne!(slow.status().layout_version, Some(version));
    release.send(())?;
    until(|| owner.status().layout_pending_peers == Some(0)).await;
    drop(runtime);
    third.close().await?;
    pair.close().await
}

#[tokio::test]
async fn saving_supersedes_a_connected_desktops_layout_with_an_offline_third_device()
-> Result<(), ClientError> {
    let pair = DesktopPair::new().await?;
    let main = pair.approach.desktop;
    let laptop = pair.to;
    let prior = pair.receiver.runtime().desktop_input.host_and_access()?.1;
    let invite = pair.sender.issue_precode(now() + 300, Some(1)).await?;
    let third = NativeClient::join_with_resources(
        pair.directory.path().join("offline-desktop"),
        &invite,
        Ipv4Addr::LOCALHOST,
        desktop_resources(&pair._relay),
    )
    .await?;
    assert_eq!(
        third.request_admission(&invite).await?,
        crate::manual_admission::AdmissionStage::Complete
    );
    let offline = VerifyingKey::from_bytes(third.address().id.as_bytes())?;
    pair.receiver.sync_services(pair.sender.address()).await?;
    third.close().await?;

    let main_runtime = pair.sender.runtime();
    let laptop_runtime = pair.receiver.runtime();
    let laptop_input = &laptop_runtime.desktop_input;
    // Replay the membership view without the third peer while a monitor
    // refresh is in flight. Its late completion cannot repopulate status.
    let current = laptop_input.host_and_access()?.1;
    laptop_input.remember_display(offline, &pair.approach.monitors);
    assert!(laptop_input.status().display_sizes.contains_key(&offline));
    laptop_input.enforce_shared_access(prior);
    laptop_input.remember_display(offline, &pair.approach.monitors);
    assert!(!laptop_input.status().display_sizes.contains_key(&offline));
    laptop_input.enforce_shared_access(current.clone());
    assert!(Arc::ptr_eq(&laptop_input.host_and_access()?.1, &current));
    let stale = SavedLayout {
        revision: 7,
        author: offline,
        arrangement: Arrangement::new(
            [(laptop, 0), (offline, 100)]
                .into_iter()
                .map(|(node, x)| Placement {
                    node,
                    offset: Point::new(x, 0),
                    monitors: pair.approach.monitors.clone(),
                })
                .collect(),
        )?,
    };
    assert!(stale.arrangement.desktop(main).is_none());
    assert!(
        laptop_input
            .state
            .lock()
            .unwrap()
            .access
            .as_ref()
            .unwrap()
            .member(offline)
    );
    assert!(matches!(
        laptop_input.accept_layout(offline, stale).await?,
        Reply::Arranged
    ));

    assert_eq!(pair.layout.revision, 1);
    assert!(matches!(
        drop_request(
            &main_runtime.resources,
            laptop,
            Request::Arrange(pair.layout.clone())
        )
        .await?,
        Reply::LayoutTooOld(7)
    ));
    pair.sender
        .save_desktop_input_layout(
            pair.layout.arrangement.placements().to_vec(),
            Some(pair.layout.version()),
        )
        .await?;
    let saved = main_runtime
        .desktop_input
        .state
        .lock()
        .unwrap()
        .settings
        .layout
        .clone()
        .unwrap();
    assert_eq!(saved.version(), (8, main));
    let main_input = &main_runtime.desktop_input;
    assert_eq!(main_input.status().layout_pending_peers, Some(1));
    main_input.tasks.lock().unwrap().push(tokio::spawn(
        main_input
            .clone()
            .maintain_layout(Arc::downgrade(&main_runtime)),
    ));
    until(|| main_input.status().layout_pending_peers == Some(0)).await;
    let disk: Settings = serde_json::from_slice(&fs::read(&laptop_input.path)?)?;
    let received = disk.layout.unwrap();
    assert_eq!(received.version(), saved.version());
    assert_eq!(received.arrangement, saved.arrangement);
    drop(laptop_runtime);
    drop(main_runtime);
    pair.close().await
}

#[tokio::test]
async fn desktop_stream_window_suspends_only_its_peer_and_restores_warm_standby()
-> Result<(), ClientError> {
    let pair = DesktopPair::new().await?;
    let local = pair.approach.desktop;
    let invite = pair.sender.issue_precode(now() + 300, Some(1)).await?;
    let other = NativeClient::join_with_resources(
        pair.directory.path().join("other-desktop"),
        &invite,
        Ipv4Addr::LOCALHOST,
        desktop_resources(&pair._relay),
    )
    .await?;
    assert_eq!(
        other.request_admission(&invite).await?,
        crate::manual_admission::AdmissionStage::Complete
    );
    let other_peer = VerifyingKey::from_bytes(other.address().id.as_bytes())?;
    {
        let other_host = Arc::new(RecordingHost::default());
        let other_runtime = other.runtime();
        let mut state = other_runtime.desktop_input.state.lock().unwrap();
        state.host = Some(other_host.clone());
        state.drag_host = Some(other_host);
    }
    other.set_desktop_input_enabled(true).await?;
    other.set_desktop_input_permission(local, true).await?;
    pair.sender.sync_services(other.address()).await?;
    pair.receiver.sync_services(pair.sender.address()).await?;
    pair.sender
        .arrange_desktop_input(other_peer, Edge::Left, 0)
        .await?;

    let runtime = pair.sender.runtime();
    let owner = runtime.desktop_input.clone();
    let layout = owner.state.lock().unwrap().settings.layout.clone().unwrap();
    for peer in [pair.to, other_peer] {
        assert!(matches!(
            drop_request(&runtime.resources, peer, Request::Arrange(layout.clone())).await?,
            Reply::Arranged
        ));
    }
    owner.tasks.lock().unwrap().push(tokio::spawn(
        owner.clone().maintain_standby(runtime.resources.clone()),
    ));
    until(|| owner.status().standby == [pair.to, other_peer].into()).await;

    let (active, task) = pair.start_control().await?;
    let handoff = owner.begin_handoff(other_peer).unwrap();
    let other_window = owner.suspend_for_stream(other_peer);
    tokio::pin!(other_window);
    assert!(futures_util::poll!(&mut other_window).is_pending());
    drop(handoff);
    let other_window = other_window.await;
    assert!(owner.begin_handoff(other_peer).is_none());
    assert_eq!(owner.status().controlling, Some(pair.to));
    assert_eq!(
        pair.receiver.desktop_input_status().controlled_by,
        Some(local)
    );
    for input in pressed_inputs(true) {
        active.send(input);
    }
    until(|| pair.target.0.lock().unwrap().len() == 3).await;
    drop(other_window);
    // The Win32 window owns this lease across media changes. Its drop
    // represents every path that destroys the HWND, including startup failure.
    let window = owner.suspend_for_stream(pair.to).await;
    task.await??;
    until(|| pair.receiver.desktop_input_status().controlled_by.is_none()).await;
    assert_released(&pair.target);
    let status = owner.status();
    assert_eq!(status.controlling, None);
    assert_eq!(
        status.last_reason,
        Some(DesktopInputEndReason::DesktopStream)
    );
    assert_eq!(status.suspended_for_stream, [pair.to].into());
    assert_eq!(status.standby, [other_peer].into());
    assert!(matches!(
        owner.reserve(pair.to, Direction::Outgoing),
        Err(DesktopInputIssue::Busy)
    ));
    assert_eq!(
        select_neighbour(
            &runtime.resources,
            &owner,
            &layout.arrangement,
            &pair.approach
        )
        .await
        .unwrap(),
        None
    );
    let left = Approach {
        edge: Edge::Left,
        point: Point::new(0, 50),
        ..pair.approach.clone()
    };
    assert_eq!(
        select_neighbour(&runtime.resources, &owner, &layout.arrangement, &left)
            .await
            .unwrap(),
        Some(other_peer)
    );
    drop(owner.reserve(other_peer, Direction::Outgoing)?);

    drop(window);
    assert_eq!(owner.status().standby, [pair.to, other_peer].into());
    assert!(owner.status().suspended_for_stream.is_empty());
    let (_, resumed) = pair.start_control().await?;
    assert!(pair.sender.force_release_desktop_input());
    resumed.await??;
    other.close().await?;
    drop(runtime);
    pair.close().await
}

#[tokio::test]
async fn admitted_force_reclaim_from_both_ends_releases_all_input() -> Result<(), ClientError> {
    let pair = DesktopPair::new().await?;
    for (client, peer) in [
        (&pair.sender, &pair.receiver),
        (&pair.receiver, &pair.sender),
    ] {
        let (active, task) = pair.start_control().await?;
        for input in pressed_inputs(true) {
            active.send(input);
        }
        until(|| pair.target.0.lock().unwrap().len() == 3).await;
        assert!(client.force_release_desktop_input());
        assert!(!client.force_release_desktop_input());
        assert_eq!(
            client.desktop_input_status().last_reason,
            Some(DesktopInputEndReason::ForceReleased)
        );
        if std::ptr::eq(client, &pair.receiver) {
            assert_released(&pair.target);
        }
        task.await??;
        until(|| {
            peer.desktop_input_status().last_reason == Some(DesktopInputEndReason::PeerReleased)
        })
        .await;
        assert_eq!(pair.sender.desktop_input_status().controlling, None);
        assert_eq!(pair.receiver.desktop_input_status().controlled_by, None);
        if std::ptr::eq(client, &pair.sender) {
            assert_released(&pair.target);
        }
    }
    pair.close().await
}

#[tokio::test]
async fn files_only_revoke_cancels_the_armed_and_prepared_gesture() -> Result<(), ClientError> {
    let pair = DesktopPair::new().await?;
    let files_rule_revision = grant_drop_files(&pair.receiver, &pair.sender).await?;
    pair.receiver
        .enable_files(pair.directory.path().join("incoming"))
        .await?;
    pair.sender.sync_services(pair.receiver.address()).await?;
    let source = pair.sender.runtime().desktop_input.clone();
    let target = pair.receiver.runtime().desktop_input.clone();
    let armed = CancellationToken::new();
    source.state.lock().unwrap().armed_drag = Some(ArmedDrag {
        point: pair.approach.point,
        edge: pair.approach.edge,
        peers: [pair.to].into(),
        cancel: armed.clone(),
    });

    let prepared = target.reserve(pair.approach.desktop, Direction::Incoming)?;
    let gesture = prepared.begin_drag(None)?;
    assert!(!gesture.is_cancelled());
    pair.receiver
        .set_service_rule(
            pair.to,
            Service::Files,
            Some(files_rule_revision),
            crate::service_policy::ServiceRule::default(),
        )
        .await?;
    assert!(gesture.is_cancelled());
    assert_eq!(
        prepared.stop.reason(),
        Some(DesktopInputEndReason::PeerRevoked)
    );
    pair.sender.sync_services(pair.receiver.address()).await?;
    assert!(armed.is_cancelled());
    assert!(source.state.lock().unwrap().armed_drag.is_none());

    let desktop = target.reserve(pair.approach.desktop, Direction::Incoming)?;
    let access = target.state.lock().unwrap().access.clone().unwrap();
    target.enforce_access(&access);
    assert!(
        !desktop.stop.token.is_cancelled(),
        "DesktopInput permission still applies"
    );
    drop(prepared);
    assert!(
        !desktop.stop.token.is_cancelled(),
        "the cancelled generation cannot end its successor"
    );
    drop(desktop);
    pair.close().await
}

#[tokio::test]
async fn admitted_drag_hover_has_no_payload_and_escape_return_and_forbidden_cancel()
-> Result<(), ClientError> {
    let pair = DesktopPair::new().await?;
    let root = pair.directory.path();
    let inbox = root.join("inbox");
    grant_drop_files(&pair.receiver, &pair.sender).await?;
    pair.receiver.enable_files(&inbox).await?;
    pair.sender.sync_services(pair.receiver.address()).await?;
    let file = root.join("hover.txt");
    fs::write(&file, "payload must stay on the source")?;

    for cancel in [
        Input::Key {
            key: PhysicalKey {
                page: 7,
                usage: 0x29,
            },
            down: true,
        },
        Input::Motion(Point::new(-20, 0)),
        Input::Button {
            button: Button::Left,
            down: false,
        },
    ] {
        let files = OwnedFileSelection::open(vec![file.clone()]).await?;
        let id = files.drag_descriptor()?.id().to_owned();
        let (input, control) = pair.cross(Some(files)).await?;
        assert_eq!(
            pair.receiver.desktop_input_status().drag,
            DesktopDragStatus::Hovering
        );
        assert!(matches!(
            drop_request(
                &pair.receiver.runtime().resources,
                pair.approach.desktop,
                Request::TakeDroppedFile { id: id.clone() }
            )
            .await?,
            Reply::Rejected
        ));
        assert!(pair.receiver.file_tasks().is_empty());
        assert_eq!(fs::read_dir(&inbox)?.count(), 0);

        let edge_clears = pair.source.8.load(Ordering::Relaxed);
        input.send(cancel);
        let runtime = pair.sender.runtime();
        match cancel {
            Input::Key { .. } => {
                until(|| {
                    pair.sender.desktop_input_status().last_reason
                        == Some(DesktopInputEndReason::Escape)
                })
                .await
            }
            Input::Motion(_) => {
                until(|| {
                    pair.sender.desktop_input_status().last_reason
                        == Some(DesktopInputEndReason::Returned)
                })
                .await
            }
            _ => {
                // A forbidden button-up gets an explicit discard over a
                // separate stream, but leaves ordinary input running.
                until(|| {
                    pair.receiver.desktop_input_status().drag == DesktopDragStatus::Idle
                        && !runtime
                            .desktop_input
                            .state
                            .lock()
                            .unwrap()
                            .released
                            .contains_key(&id)
                })
                .await;
                assert_eq!(
                    pair.sender.desktop_input_status().controlling,
                    Some(pair.to)
                );
                assert_eq!(pair.source.8.load(Ordering::Relaxed), edge_clears + 1);
                assert!(pair.sender.force_release_desktop_input());
            }
        }
        control.await??;
        until(|| pair.receiver.desktop_input_status().controlled_by.is_none()).await;
        assert_eq!(
            pair.receiver.desktop_input_status().drag,
            DesktopDragStatus::Idle
        );
        assert!(
            runtime
                .desktop_input
                .state
                .lock()
                .unwrap()
                .released
                .is_empty()
        );
        assert!(pair.receiver.file_tasks().is_empty());
        assert_eq!(fs::read_dir(&inbox)?.count(), 0);
    }
    pair.close().await
}

#[tokio::test]
async fn admitted_drop_saves_single_files_groups_and_tree_while_input_is_live()
-> Result<(), ClientError> {
    let pair = DesktopPair::new().await?;
    let root = pair.directory.path();
    let inbox = root.join("inbox");
    grant_drop_files(&pair.receiver, &pair.sender).await?;
    pair.receiver.enable_files(&inbox).await?;
    pair.sender.sync_services(pair.receiver.address()).await?;
    let one = root.join("single.txt");
    let two = root.join("two.txt");
    let tree = root.join("directory");
    let empty = tree.join("nested/empty");
    fs::create_dir_all(&empty)?;
    fs::write(&one, "single body")?;
    fs::write(&two, "second body")?;
    let large = tree.join("nested/body.bin");
    const BYTES: u64 = 16 * 1024 * 1024;
    fs::File::create(&large)?.set_len(BYTES)?;

    for (name, paths) in [
        ("single", vec![one.clone()]),
        ("multi", vec![one.clone(), two.clone()]),
        ("tree", vec![tree.clone()]),
    ] {
        let destination = root.join(name);
        fs::create_dir(&destination)?;
        *pair.target.3.lock().unwrap() = Some(destination.clone());
        let selection = OwnedFileSelection::open(paths).await?;
        let offer = selection.drag_descriptor()?;
        let ids = offer
            .items
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>();
        let (input, control) = pair.cross(Some(selection)).await?;
        assert_eq!(
            pair.receiver.desktop_input_status().drag,
            DesktopDragStatus::Hovering
        );
        input.send(Input::Button {
            button: Button::Left,
            down: false,
        });
        until(|| pair.receiver.desktop_input_status().drag != DesktopDragStatus::Hovering).await;
        if name == "tree" {
            assert_eq!(
                pair.receiver.desktop_input_status().drag,
                DesktopDragStatus::Transferring(1)
            );
            let wheel = Input::Wheel {
                horizontal: false,
                delta: 120,
            };
            input.send(wheel);
            until(|| pair.target.0.lock().unwrap().contains(&wheel)).await;
            assert_eq!(
                pair.receiver.desktop_input_status().drag,
                DesktopDragStatus::Transferring(1)
            );
        }
        assert!(pair.sender.force_release_desktop_input());
        control.await??;
        until(|| pair.receiver.desktop_input_status().controlled_by.is_none()).await;
        tokio::time::timeout(Duration::from_secs(30), async {
            while !ids.iter().all(|id| {
                pair.receiver.file_tasks().iter().any(|task| {
                    task.id == *id && task.state == crate::file_transfer::FileState::Complete
                })
            }) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        if name == "tree" {
            assert!(destination.join("directory/nested/empty").is_dir());
            assert_eq!(
                fs::metadata(destination.join("directory/nested/body.bin"))?.len(),
                BYTES
            );
        } else {
            assert_eq!(
                fs::read_to_string(destination.join("single.txt"))?,
                "single body"
            );
            if name == "multi" {
                assert_eq!(
                    fs::read_to_string(destination.join("two.txt"))?,
                    "second body"
                );
            }
        }
        until(|| pair.receiver.desktop_input_status().drag == DesktopDragStatus::Idle).await;
    }
    assert_eq!(fs::read_dir(inbox)?.count(), 0);
    pair.close().await
}

#[test]
fn pending_release_queue_enforces_strict_fifo_order() {
    let esc_down = Input::Key {
        key: ESCAPE_KEY,
        down: true,
    };
    let esc_up = Input::Key {
        key: ESCAPE_KEY,
        down: false,
    };
    let left_up = Input::Button {
        button: Button::Left,
        down: false,
    };

    let mut queue = PendingReleaseQueue::default();
    let mut injected = Vec::new();

    // First release fails and is queued.
    assert!(queue.release_or_queue(esc_down, |_| Err::<(), _>(())));
    assert!(!queue.is_empty());

    // Subsequent releases MUST NOT attempt immediate out-of-order injection while queue is non-empty.
    assert!(queue.release_or_queue(esc_up, |event| {
        injected.push(event);
        Ok::<(), ()>(())
    }));
    assert!(queue.release_or_queue(left_up, |event| {
        injected.push(event);
        Ok::<(), ()>(())
    }));
    assert!(injected.is_empty());

    // Retry flush succeeds on esc_down, fails on esc_up: must stop before left_up.
    let drained = queue.flush_in_order(|event| {
        if event == esc_up {
            Err(())
        } else {
            injected.push(event);
            Ok(())
        }
    });
    assert!(!drained);
    assert_eq!(injected, vec![esc_down]);

    // Next retry flush drains the remaining ordered suffix strictly in FIFO order.
    let drained = queue.flush_in_order(|event| {
        injected.push(event);
        Ok::<(), ()>(())
    });
    assert!(drained);
    assert!(queue.is_empty());
    assert_eq!(injected, vec![esc_down, esc_up, left_up]);
}

#[tokio::test]
async fn resume_emits_escape_before_mouse_button_release() -> Result<(), ClientError> {
    let directory = tempfile::tempdir()?;
    let owner = NativeDesktopInput::open(directory.path().join("input.json"))?;
    let host = Arc::new(RecordingHost::default());
    {
        let mut state = owner.state.lock().unwrap();
        state.host = Some(host.clone());
        state.drag_host = Some(host.clone());
    }
    let local = p2panda_core::SigningKey::from_bytes(&[1; 32]).verifying_key();
    let peer = p2panda_core::SigningKey::from_bytes(&[2; 32]).verifying_key();
    let stop = FocusStop::new(CancellationToken::new());
    let focus = 9;
    owner.state.lock().unwrap().focus = Some(Focus {
        generation: focus,
        peer,
        direction: Direction::Incoming,
        established: false,
        stop: stop.clone(),
        pressed: HeldInput::default(),
        dragging: false,
    });
    let arrangement = Arrangement::new(vec![
        Placement {
            node: local,
            monitors: host.monitors()?,
            offset: Point::default(),
        },
        Placement {
            node: peer,
            monitors: host.monitors()?,
            offset: Point::new(100, 0),
        },
    ])?;
    let lease = Lease {
        owner: owner.clone(),
        host: host.clone(),
        drag_host: Some(host.clone()),
        generation: focus,
        local,
        peer,
        stop,
        layout: SavedLayout {
            revision: 1,
            author: peer,
            arrangement: arrangement.clone(),
        },
        arrangement,
    };
    let (a, b) = connected_streams();
    let receiver = tokio::spawn(lease.receive((b, None), 1, Point::new(5, 5), None, None));
    let (mut send, mut recv) = a.split();
    assert!(matches!(
        recv.read_control::<Reply>().await?,
        Reply::Accepted { focus: 9, .. }
    ));
    send.write_control(&Event::Begin { focus }).await?;
    assert!(matches!(read(&mut recv).await?, Event::Ready { focus: 9 }));

    let left_down = Input::Button {
        button: Button::Left,
        down: true,
    };
    let left_up = Input::Button {
        button: Button::Left,
        down: false,
    };
    send.write_control(&Event::Ordered {
        motion_fence: None,
        focus,
        grant: 0,
        sequence: 1,
        input: left_down,
    })
    .await?;

    // Let the initial grant go stale so the receiver pauses and requests resync.
    tokio::time::sleep(INPUT_FRESHNESS + Duration::from_millis(50)).await;
    let dummy_key = Input::Key {
        key: PhysicalKey {
            page: 7,
            usage: 0x04,
        },
        down: true,
    };
    send.write_control(&Event::Ordered {
        motion_fence: None,
        focus,
        grant: 0,
        sequence: 2,
        input: dummy_key,
    })
    .await?;
    let grant = loop {
        if let Event::Grant {
            grant,
            resync: true,
            ..
        } = read(&mut recv).await?
        {
            break grant;
        }
    };

    // Left button was released during the pause -> Resume must inject Escape down+up
    // BEFORE releasing Button::Left so an in-progress native drag is cancelled.
    send.write_control(&Event::Resume {
        motion_epoch: None,
        focus,
        grant,
        sequence: 3,
        held: HeldInput::default(),
    })
    .await?;
    let expected = [
        left_down,
        Input::Key {
            key: ESCAPE_KEY,
            down: true,
        },
        Input::Key {
            key: ESCAPE_KEY,
            down: false,
        },
        left_up,
    ];
    // Assert Resume itself emitted the full Escape down+up + button up sequence BEFORE Leave.
    until(|| host.0.lock().unwrap().len() >= expected.len()).await;
    assert_eq!(*host.0.lock().unwrap(), expected);

    send.write_control(&Event::Leave { focus }).await?;
    tokio::time::timeout(FOCUS_TIMEOUT + Duration::from_secs(1), receiver).await???;
    assert_eq!(*host.0.lock().unwrap(), expected);
    Ok(())
}

#[tokio::test]
async fn standby_stream_non_standby_reply_clears_layout_ack_for_current_version()
-> Result<(), ClientError> {
    let pair = DesktopPair::new().await?;
    {
        let sender_runtime = pair.sender.runtime();
        let sender_owner = sender_runtime.desktop_input.clone();
        let receiver_runtime = pair.receiver.runtime();
        let receiver_owner = receiver_runtime.desktop_input.clone();

        let current_layout = sender_owner
            .state
            .lock()
            .unwrap()
            .settings
            .layout
            .clone()
            .expect("saved layout");
        let current_version = current_layout.version();
        sender_owner
            .state
            .lock()
            .unwrap()
            .layout_acks
            .insert(pair.to);

        // Clearing an ack for a non-matching version or from a cancelled standby task
        // must leave current layout_acks intact.
        let active_cancel = CancellationToken::new();
        let stale_version = (current_version.0.saturating_add(1), current_version.1);
        sender_owner.clear_layout_ack_if_current(pair.to, stale_version, &active_cancel);
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        sender_owner.clear_layout_ack_if_current(pair.to, current_version, &cancelled);
        assert!(
            sender_owner
                .state
                .lock()
                .unwrap()
                .layout_acks
                .contains(&pair.to)
        );

        // Temporary rejection (e.g. sharing disabled / lock screen) replies Reply::Rejected
        // and MUST NOT clear layout_acks.
        receiver_owner.state.lock().unwrap().settings.enabled = false;
        let disabled_cancel = CancellationToken::new();
        sender_owner.state.lock().unwrap().standby.insert(
            pair.to,
            Standby {
                cancel: disabled_cancel.clone(),
                ready: false,
                version: current_version,
            },
        );
        sender_owner
            .clone()
            .standby_stream(
                sender_runtime.resources.clone(),
                pair.to,
                current_version,
                disabled_cancel,
            )
            .await;
        assert!(
            sender_owner
                .state
                .lock()
                .unwrap()
                .layout_acks
                .contains(&pair.to),
            "temporary Reply::Rejected must preserve layout_acks"
        );
        receiver_owner.state.lock().unwrap().settings.enabled = true;

        // Confirmed layout mismatch replies Reply::Declined(LayoutChanged) and clears layout_acks.
        receiver_owner.state.lock().unwrap().settings.layout = None;

        let cancel = CancellationToken::new();
        sender_owner.state.lock().unwrap().standby.insert(
            pair.to,
            Standby {
                cancel: cancel.clone(),
                ready: false,
                version: current_version,
            },
        );
        sender_owner
            .clone()
            .standby_stream(
                sender_runtime.resources.clone(),
                pair.to,
                current_version,
                cancel,
            )
            .await;

        assert!(
            !sender_owner
                .state
                .lock()
                .unwrap()
                .layout_acks
                .contains(&pair.to),
            "confirmed LayoutChanged reply must clear peer from layout_acks so maintain_layout re-sends Arrange"
        );
    }

    pair.close().await
}

#[tokio::test]
async fn absent_drag_host_keeps_pointer_routing_and_declines_file_drop() -> Result<(), ClientError>
{
    let directory = tempfile::tempdir()?;
    let owner = NativeDesktopInput::open(directory.path().join("input.json"))?;
    let host = Arc::new(RecordingHost::default());
    owner.state.lock().unwrap().host = Some(host.clone());
    // Explicitly leave drag_host as None (simulating Session-0 service without a User Companion).
    owner.set_drag_host(None);
    let local = p2panda_core::SigningKey::from_bytes(&[31; 32]).verifying_key();
    let peer = p2panda_core::SigningKey::from_bytes(&[32; 32]).verifying_key();
    let arrangement = Arrangement::new(vec![
        Placement {
            node: local,
            monitors: host.monitors()?,
            offset: Point::default(),
        },
        Placement {
            node: peer,
            monitors: host.monitors()?,
            offset: Point::new(100, 0),
        },
    ])?;

    // 1. Pointer and key routing still work when drag_host is None.
    let stop = FocusStop::new(CancellationToken::new());
    let focus = 11;
    owner.state.lock().unwrap().focus = Some(Focus {
        generation: focus,
        peer,
        direction: Direction::Incoming,
        established: false,
        stop: stop.clone(),
        pressed: HeldInput::default(),
        dragging: false,
    });
    let lease = Lease {
        owner: owner.clone(),
        host: host.clone(),
        drag_host: None,
        generation: focus,
        local,
        peer,
        stop,
        layout: SavedLayout {
            revision: 1,
            author: peer,
            arrangement: arrangement.clone(),
        },
        arrangement: arrangement.clone(),
    };
    let (a, b) = connected_streams();
    let receiver = tokio::spawn(lease.receive((b, None), 1, Point::new(10, 10), None, None));
    let (mut send, mut recv) = a.split();
    assert!(matches!(
        recv.read_control::<Reply>().await?,
        Reply::Accepted { focus: 11, .. }
    ));
    send.write_control(&Event::Begin { focus }).await?;
    assert!(matches!(read(&mut recv).await?, Event::Ready { focus: 11 }));
    let key = PhysicalKey {
        page: 7,
        usage: 0x04,
    };
    send.write_control(&Event::Ordered {
        motion_fence: None,
        focus,
        grant: 0,
        sequence: 1,
        input: Input::Motion(Point::new(5, 3)),
    })
    .await?;
    send.write_control(&Event::Ordered {
        motion_fence: None,
        focus,
        grant: 0,
        sequence: 2,
        input: Input::Key { key, down: true },
    })
    .await?;
    send.write_control(&Event::Ordered {
        motion_fence: None,
        focus,
        grant: 0,
        sequence: 3,
        input: Input::Key { key, down: false },
    })
    .await?;
    send.write_control(&Event::Leave { focus }).await?;
    receiver.await??;
    assert_eq!(host.cursor()?, Point::new(15, 13));
    assert_eq!(
        *host.0.lock().unwrap(),
        vec![
            Input::Key { key, down: true },
            Input::Key { key, down: false },
        ]
    );

    // 2. Incoming file drag-and-drop declines BEFORE sending Accepted when drag_host is None
    //    so the sender receives a peer-visible Decline/Reject reply.
    let stop = FocusStop::new(CancellationToken::new());
    let focus = 12;
    owner.state.lock().unwrap().focus = Some(Focus {
        generation: focus,
        peer,
        direction: Direction::Incoming,
        established: false,
        stop: stop.clone(),
        pressed: HeldInput::default(),
        dragging: false,
    });
    let lease = Lease {
        owner: owner.clone(),
        host: host.clone(),
        drag_host: None,
        generation: focus,
        local,
        peer,
        stop,
        layout: SavedLayout {
            revision: 1,
            author: peer,
            arrangement: arrangement.clone(),
        },
        arrangement: arrangement.clone(),
    };
    let (a, b) = connected_streams();
    let (_send, mut recv) = a.split();
    let selection = DragSelection {
        items: vec![crate::native_file_transfer::DragFile {
            id: "0123456789abcdef0123456789abcdef".into(),
            name: "demo.txt".into(),
            size: 12,
            tree_entries: None,
            preview: None,
        }],
    };
    let approach = Approach {
        desktop: peer,
        edge: Edge::Right,
        point: Point::new(1919, 10),
        monitors: vec![Rect::new(0, 0, 1920, 1080)],
    };
    let receive_task = tokio::spawn(lease.receive(
        (b, None),
        1,
        Point::new(10, 10),
        Some(approach),
        Some(selection),
    ));
    assert!(
        matches!(
            recv.read_control::<Reply>().await?,
            Reply::Declined(DesktopInputIssue::Unavailable)
        ),
        "sender must receive peer-visible Declined(Unavailable) before Accepted when drag_host is absent"
    );
    let err = receive_task
        .await?
        .expect_err("file drag must decline when drag_host is absent");
    assert_eq!(
        err.downcast_ref::<DesktopInputIssue>().copied(),
        Some(DesktopInputIssue::Unavailable),
        "unexpected error: {err}"
    );

    // 3. Dynamically attaching drag_host via set_drag_host enables subsequent drop preparation.
    owner.set_drag_host(Some(host.clone()));
    assert!(owner.state.lock().unwrap().drag_host.is_some());
    owner.stop();
    assert!(owner.state.lock().unwrap().drag_host.is_none());
    Ok(())
}

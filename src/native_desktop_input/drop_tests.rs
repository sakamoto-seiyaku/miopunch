use super::*;
use crate::resources::{Resource, ResourceConfig, ResourceTable, ResourceUse};
use std::{fs, net::Ipv4Addr};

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

#[tokio::test]
async fn released_selection_saves_all_roots_only_in_the_chosen_folder() -> Result<(), ClientError> {
    let mut config = iroh_relay::server::ServerConfig::default();
    config.relay = Some(iroh_relay::server::RelayConfig::new((
        Ipv4Addr::LOCALHOST,
        0,
    )));
    let relay = iroh_relay::server::Server::spawn(config).await?;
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
    let root = tempfile::tempdir()?;
    let path = root.path();
    let sender = NativeClient::create_with_resources(
        path.join("sender"),
        Ipv4Addr::LOCALHOST,
        resources.clone(),
    )
    .await?;
    sender
        .export_recovery_card_to(path.join("card"), None)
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
    let inbox = path.join("default");
    let target = path.join("chosen");
    fs::create_dir(&target)?;
    receiver.enable_files(&inbox).await?;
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
    let early = input.receive_drop(from, offer.clone(), target.clone())?;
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
    let completed = input.receive_drop(from, offer.clone(), target.clone())?;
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
            .receive_drop(from, offer, target.clone())?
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
        let expected: Vec<u8> = (0..8 * 1024 * 1024).map(|offset| (offset % 251) as u8).collect();
        fs::write(&source, &expected)?;
        let selection = OwnedFileSelection::open(vec![source]).await?;
        let offer = selection.drag_descriptor()?;
        let task = offer.id().to_owned();
        sender.runtime().desktop_input.state.lock().unwrap().released.insert(
            task.clone(),
            ReleasedSelection {
                peer: to,
                files: selection,
                released_at: Instant::now(),
                holder: Default::default(),
            },
        );
        receiver.test_cut_file_after(name.to_owned(), 256 * 1024, true);
        let outcome = input.receive_drop(from, offer, target.clone())?;
        assert_eq!(tokio::time::timeout(Duration::from_secs(90), outcome).await??,
            Err(FileError::Paused.to_string()));
        let paused = receiver.file_tasks().into_iter().find(|row| row.id == task).unwrap();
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
        receiver.set_file_receive_folder(crate::native_client::FileReceiveFolder::ChosenDirectory(changed.clone())).await?;
        assert_eq!(sender.file_tasks().into_iter().find(|row| row.id == task).unwrap().attempts, 1);
        sender.continue_file(&task).await?;
        let reply = tokio::time::timeout(
            Duration::from_secs(45),
            drop_request(&receiver.runtime().resources, from, request()),
        ).await??;
        let Reply::DropFinished(Ok(receipt)) = reply else { panic!("resumed drop did not report its saved receipt") };
        let sent = sender.file_tasks().into_iter().find(|row| row.id == task).unwrap();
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
struct RecordingHost(Mutex<Vec<Input>>, Mutex<Point>, Mutex<Option<Vec<Rect>>>);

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
    fn receive_route(&self, _: u64, _: CancellationToken) -> bool {
        true
    }
    fn resume_local(&self, _: u64) {}
    fn place(&self, point: Point) -> io::Result<()> {
        *self.1.lock().unwrap() = point;
        Ok(())
    }
    fn inject(&self, input: Input) -> io::Result<()> {
        self.0.lock().unwrap().push(input);
        Ok(())
    }
    fn release(&self, input: Input) {
        self.0.lock().unwrap().push(input);
    }
    fn cursor(&self) -> io::Result<Point> {
        Ok(*self.1.lock().unwrap())
    }
    #[cfg(windows)]
    fn route(&self, _: u64, _: CancellationToken, _: bool) -> bool {
        unreachable!()
    }
    #[cfg(windows)]
    fn arm_drag_edge(&self, _: Point, _: Point) {
        unreachable!()
    }
    #[cfg(windows)]
    fn held_input(&self) -> (Instant, HeldInput) {
        unreachable!()
    }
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
    for (commit, resized) in [(false, false), (true, false), (true, true)] {
        let host = Arc::new(RecordingHost::default());
        host.place(start)?;
        let focus = 7;
        let cancel = CancellationToken::new();
        owner.state.lock().unwrap().focus = Some(Focus {
            generation: focus,
            peer: a,
            direction: Direction::Incoming,
            established: false,
            cancel: cancel.clone(),
        });
        let lease = Lease {
            owner: owner.clone(),
            host: host.clone(),
            generation: focus,
            local: b,
            peer: a,
            direction: Direction::Incoming,
            cancel,
            keys: Default::default(),
            buttons: Default::default(),
            layout: SavedLayout {
                revision: 1,
                author: a,
                arrangement: saved.clone(),
            },
            arrangement: arrangement.clone(),
        };
        let (remote, local) = connected_streams();
        let receiver =
            tokio::spawn(lease.receive(local, 1, Point::new(1, 20), Some(approach.clone()), None));
        let (mut send, mut recv) = remote.split();
        assert!(matches!(
            recv.read_control::<Reply>().await?,
            Reply::Accepted {
                monitors: Some(_),
                ..
            }
        ));
        send.write_control(&Event::Begin { focus }).await?;
        assert!(matches!(read(&mut recv).await?, Event::Ready { focus: 7 }));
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
                        issue: DesktopInputIssue::DisplayChanged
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
    let cancel = CancellationToken::new();
    owner.state.lock().unwrap().focus = Some(Focus {
        generation: focus,
        peer: a,
        direction: Direction::Incoming,
        established: false,
        cancel: cancel.clone(),
    });
    let lease = Lease {
        owner: owner.clone(),
        host: host.clone(),
        generation: focus,
        local: b,
        peer: a,
        direction: Direction::Incoming,
        cancel,
        layout: SavedLayout {
            revision: 1,
            author: a,
            arrangement: saved.clone(),
        },
        arrangement: approach.project(&saved, b, monitors.clone()).unwrap(),
        keys: Default::default(),
        buttons: Default::default(),
    };
    let (remote, local) = connected_streams();
    let at = approach.point;
    let receiver = tokio::spawn(lease.receive(local, 1, Point::new(1, 60), Some(approach), None));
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
    for expected in [
        Input::Motion(Point::new(5, 0)),
        down,
        Input::Motion(Point::new(7, 0)),
    ] {
        assert!(matches!(queue.recv().await, Capture::Event { input, .. } if input == expected));
    }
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
    let local = p2panda_core::SigningKey::from_bytes(&[1; 32]).verifying_key();
    let peer = p2panda_core::SigningKey::from_bytes(&[2; 32]).verifying_key();
    let cancel = CancellationToken::new();
    let focus = 7;
    owner.state.lock().unwrap().focus = Some(Focus {
        generation: focus,
        peer,
        direction: Direction::Incoming,
        established: false,
        cancel: cancel.clone(),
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
        generation: focus,
        local,
        peer,
        direction: Direction::Incoming,
        cancel,
        layout: SavedLayout {
            revision: 1,
            author: peer,
            arrangement: arrangement.clone(),
        },
        arrangement,
        keys: Default::default(),
        buttons: Default::default(),
    };
    let (a, b) = connected_streams();
    let receiver = tokio::spawn(lease.receive(b, 1, Point::new(5, 5), None, None));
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

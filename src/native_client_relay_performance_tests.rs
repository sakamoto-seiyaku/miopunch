//! Native MID1 first-dial and protected-switch acceptance.
use super::*;
use crate::{
    file_transfer::{FileState, FileTaskStatus},
    resources::{LanDiscovery, Resource, ResourceConfig, ResourceTable, ResourceUse},
    terminal::{TerminalInput, TerminalProvider, TerminalRequest},
};
use futures_util::{FutureExt, StreamExt};
use std::{
    panic::AssertUnwindSafe,
    sync::atomic::{AtomicBool, Ordering},
};
use tokio::time::{Instant, sleep, timeout};

fn configuration() -> ResourceConfig {
    ResourceConfig {
        lan_discovery: LanDiscovery::Disabled,
        udp_direct_disabled: true,
        tcp_listen: Some((Ipv4Addr::LOCALHOST, 0).into()),
        ..ResourceConfig::with_defaults(ResourceTable {
            revision: 1,
            resources: vec![],
        })
    }
}

async fn join(c: &NativeClient, path: &Path, config: ResourceConfig) -> NativeClient {
    let invitation = c
        .issue_precode(crate::service_policy::now() + 300, Some(1))
        .await
        .unwrap();
    let node = NativeClient::join_with_resources(path, &invitation, Ipv4Addr::LOCALHOST, config)
        .await
        .unwrap();
    assert_eq!(
        node.request_admission(&invitation).await.unwrap(),
        AdmissionStage::Complete
    );
    node
}

#[tokio::test]
async fn real_mid1_find_waits_for_a_shared_first_dial_relay_lane() {
    use crate::connection_coordinator::connection_diagnostic::next_id;
    use iroh::{EndpointAddr, RelayUrl, TransportAddr, endpoint::MemberDialOptions};
    use tokio::sync::{mpsc, oneshot};

    #[derive(Debug)]
    enum Event {
        Start(TransportAddr, Instant, Instant),
        End(TransportAddr),
    }
    struct ObservedRoute {
        address: TransportAddr,
        events: mpsc::UnboundedSender<Event>,
    }
    impl Drop for ObservedRoute {
        fn drop(&mut self) {
            let _ = self.events.send(Event::End(self.address.clone()));
        }
    }

    let root = tempfile::tempdir().unwrap();
    // Two permitted public-relay routes with a TCP listener but no handshake
    // reply. Keep them pending while C answers a real FIND.
    let first = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let second = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let urls: Vec<RelayUrl> = [&first, &second]
        .into_iter()
        .map(|listener| {
            format!("http://{}/", listener.local_addr().unwrap())
                .parse()
                .unwrap()
        })
        .collect();
    let mut config = configuration();
    config.maintenance.standby_member_limit = Some(0);
    let c = NativeClient::create_with_resources(
        root.path().join("c"),
        Ipv4Addr::LOCALHOST,
        config.clone(),
    )
    .await
    .unwrap();
    c.export_recovery_card_to(root.path().join("card"), Some("test-passphrase"))
        .await
        .unwrap();
    c.acknowledge_recovery_saved().await.unwrap();
    let b = join(&c, &root.path().join("b"), config.clone()).await;
    config.replacement = Some(
        urls.iter()
            .map(|url| Resource {
                url: url.to_string(),
                uses: [ResourceUse::DataRelay].into(),
                limitation: "held first-dial test fixture".into(),
            })
            .collect(),
    );
    let a = join(&c, &root.path().join("a"), config).await;
    for node in [&a, &b] {
        node.ping(c.address()).await.unwrap();
        node.sync_services(c.address()).await.unwrap();
    }
    let peer = b.address().id;
    let via = c.address().id;
    let runtime = a.runtime();
    let owner = &runtime.resources.member_fusion.as_ref().unwrap().0;
    let relay = &runtime.resources.member_relay.as_ref().unwrap().transport;
    assert!(owner.selected_connection(peer).is_none());

    for relay_count in [2, 1] {
        let (find, release_find) = oneshot::channel();
        let (found, found_route) = oneshot::channel();
        let relay = relay.clone();
        let candidates = futures_util::stream::once(async move {
            release_find.await.unwrap();
            let mut candidates = relay
                .candidates(peer)
                .unwrap()
                .filter(|address| {
                    std::future::ready(crate::shared_member_relay::relay_via(address) == Some(via))
                })
                .boxed();
            let address = candidates
                .next()
                .await
                .expect("member C returns an admitted MID1 route");
            found.send(address.clone()).unwrap();
            address
        })
        .boxed();
        let (events, mut observed) = mpsc::unbounded_channel();
        let attempt = next_id();
        let options = MemberDialOptions::new(Vec::new(), Vec::new(), urls[..relay_count].to_vec())
            .with_relay_candidates(candidates)
            .with_route_diagnostics(move |address, deadline| {
                let address = address.clone();
                events
                    .send(Event::Start(address.clone(), Instant::now(), deadline))
                    .unwrap();
                let route = ObservedRoute {
                    address,
                    events: events.clone(),
                };
                ((attempt, next_id()), move |_| drop(route))
            });
        let deadline = Instant::now() + Duration::from_secs(4);
        let cancel = tokio_util::sync::CancellationToken::new();
        let connect =
            owner.connect_with_routes_until(EndpointAddr::new(peer), options, deadline, &cancel);
        let observe = async {
            let Some(Event::Start(TransportAddr::Relay(url), first_at, until)) =
                observed.recv().await
            else {
                panic!("expected first public relay")
            };
            assert_eq!(url, urls[0]);
            assert_eq!(until, deadline);
            if relay_count == 2 {
                let Some(Event::Start(TransportAddr::Relay(url), second_at, until)) =
                    observed.recv().await
                else {
                    panic!("expected second public relay")
                };
                assert_eq!(url, urls[1]);
                assert_eq!(until, deadline);
                assert!(
                    second_at - first_at
                        >= ((deadline - first_at) / 4).min(Duration::from_millis(250))
                );
            }
            find.send(()).unwrap();
            let member = TransportAddr::Custom(found_route.await.unwrap());
            if relay_count == 2 {
                assert!(
                    timeout(Duration::from_millis(100), observed.recv())
                        .await
                        .is_err(),
                    "the live FIND result must queue behind both in-flight relays"
                );
                cancel.cancel();
                let mut ended = Vec::new();
                for _ in 0..2 {
                    let Some(Event::End(address)) = observed.recv().await else {
                        panic!("cancel must release both public lanes")
                    };
                    ended.push(address);
                }
                assert!(
                    urls.iter()
                        .all(|url| ended.contains(&TransportAddr::Relay(url.clone())))
                );
            } else {
                let Some(Event::Start(route, at, until)) = observed.recv().await else {
                    panic!("expected MID1 in the second lane")
                };
                assert_eq!(route, member);
                assert_eq!(until, deadline);
                assert!(
                    at - first_at >= ((deadline - first_at) / 4).min(Duration::from_millis(250))
                );
                let mut ended = Vec::new();
                for _ in 0..2 {
                    let Some(Event::End(address)) = observed.recv().await else {
                        panic!("the MID1 winner must release the public lane")
                    };
                    ended.push(address);
                }
                assert!(ended.contains(&TransportAddr::Relay(urls[0].clone())));
                assert!(ended.contains(&member));
            }
            member
        };
        let (result, member) = timeout(Duration::from_secs(5), async {
            tokio::join!(connect, observe)
        })
        .await
        .expect("mixed first dial stays within the caller's budget");
        if relay_count == 2 {
            assert!(result.is_err());
            assert!(owner.selected_connection(peer).is_none());
        } else {
            let connection = result.unwrap();
            assert_eq!(connection.remote_id(), peer);
            assert_eq!(connection.initial_data_path(), &member);
            assert_eq!(a.ping_member(peer).await.failure, None);
        }
    }
    drop(runtime);
    tokio::try_join!(a.close(), b.close(), c.close()).unwrap();
}

fn file(node: &NativeClient, id: &str) -> FileTaskStatus {
    node.file_tasks().into_iter().find(|f| f.id == id).unwrap()
}

fn attachment(node: &NativeClient) -> serde_json::Value {
    node.terminal_status()["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| !o["channel"].is_null())
        .expect("live terminal attachment")
        .clone()
}

async fn terminal_echo(node: &NativeClient, id: &str, sequence: u32) {
    let expected = format!("MIO239_{sequence}");
    // Split the literal so shell input echo cannot satisfy the output check.
    let command = format!("printf 'MIO239_'; printf '{sequence}\\n'\n");
    node.send_terminal(
        id,
        TerminalInput::Bytes {
            data: command.into_bytes(),
        },
    )
    .await
    .unwrap();
    let mut output = Vec::new();
    timeout(Duration::from_secs(5), async {
        loop {
            let reply = node
                .read_terminal(id, Duration::from_millis(100))
                .await
                .unwrap();
            assert_eq!(reply["attached"], true);
            if reply["message"]["type"] == "bytes" {
                output.extend(
                    serde_json::from_value::<Vec<u8>>(reply["message"]["data"].clone()).unwrap(),
                );
                if output
                    .windows(expected.len())
                    .any(|s| s == expected.as_bytes())
                {
                    break;
                }
            }
        }
    })
    .await
    .expect("original terminal five-second deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "real 128 MiB file, tmux and protected path-switch acceptance"]
async fn member_relay_bulk_protected_switch_keeps_file_and_terminal_streams() {
    let root = tempfile::tempdir().unwrap();
    let c = NativeClient::create_with_resources(
        root.path().join("c"),
        Ipv4Addr::LOCALHOST,
        configuration(),
    )
    .await
    .unwrap();
    c.export_recovery_card_to(root.path().join("card"), Some("test-passphrase"))
        .await
        .unwrap();
    c.acknowledge_recovery_saved().await.unwrap();
    let a = join(&c, &root.path().join("a"), configuration()).await;
    let b = join(&c, &root.path().join("b"), configuration()).await;
    for node in [&a, &b] {
        node.ping(c.address()).await.unwrap();
        node.sync_services(c.address()).await.unwrap();
    }
    a.ping(b.address()).await.unwrap();
    let ab = a.test_member_connection(b.address().id).await.unwrap();
    let ba = b.test_member_connection(a.address().id).await.unwrap();
    // Noq creates new multipath lanes on the original's client side.
    let (sender, receiver, outgoing, incoming) = if ab.side().is_client() {
        (&a, &b, ab, ba)
    } else {
        (&b, &a, ba, ab)
    };
    let originals = [outgoing.stable_id(), incoming.stable_id()];
    let outer_before = [
        a.test_member_connection(c.address().id)
            .await
            .unwrap()
            .stable_id(),
        b.test_member_connection(c.address().id)
            .await
            .unwrap()
            .stable_id(),
        c.test_member_connection(a.address().id)
            .await
            .unwrap()
            .stable_id(),
        c.test_member_connection(b.address().id)
            .await
            .unwrap()
            .stable_id(),
    ];
    {
        let runtime = sender.runtime();
        let routes = runtime
            .resources
            .member_relay
            .as_ref()
            .unwrap()
            .transport
            .candidates(receiver.address().id)
            .unwrap();
        futures_util::pin_mut!(routes);
        let mid1 = timeout(Duration::from_secs(5), routes.next())
            .await
            .unwrap()
            .unwrap();
        runtime
            .resources
            .endpoint()
            .open_data_transport_path(
                outgoing.connection(),
                iroh::TransportAddr::Custom(mid1.clone()),
            )
            .await
            .unwrap();
        timeout(Duration::from_secs(5), async {
            while !outgoing.paths().iter().any(|p| {
                p.remote_addr() == &iroh::TransportAddr::Custom(mid1.clone())
                    && p.stats().acknowledgment.is_some()
            }) {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("legal MID1 is validated on the original");
    }
    // Service synchronization uses its own policy channel. Complete it before
    // faulting the original member data paths, as in the normal file harness.
    let inbox = root.path().join("inbox");
    let peer = sender.status().await.node.node_id;
    for service in [
        crate::service_policy::Service::Files,
        crate::service_policy::Service::Terminal,
    ] {
        receiver
            .set_service_rule(
                receiver.status().await.node.node_id,
                service,
                None,
                crate::service_policy::ServiceRule {
                    allowed: [peer].into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }
    receiver.enable_files(&inbox).await.unwrap();
    receiver
        .enable_terminal(TerminalProvider {
            directory: root.path().join("terminal").to_str().unwrap().into(),
            distribution: None,
        })
        .await
        .unwrap();
    sender.sync_services(receiver.address()).await.unwrap();
    let release = Arc::new(AtomicBool::new(false));
    for (node, original) in [(sender, &outgoing), (receiver, &incoming)] {
        let allowed = original.paths().iter().filter(|p| {
            matches!(p.remote_addr(), iroh::TransportAddr::Custom(p) if p.id() == 0x6d696f646174)
        }).map(|p| p.remote_addr().clone()).collect::<Vec<_>>();
        assert!(!allowed.is_empty());
        node.runtime()
            .resources
            .member_fusion
            .as_ref()
            .unwrap()
            .0
            .test_hold_transport_paths(original, allowed, release.clone())
            .await
            .unwrap();
    }
    // Verify bidirectional same-binding probe confirmation across the
    // deliberately faulted TCP carrier.
    let probes = [&outgoing, &incoming]
        .into_iter()
        .map(|original| {
            original.paths().iter().find(|p| {
            matches!(p.remote_addr(), iroh::TransportAddr::Custom(p) if p.id() == 0x6d696f646174)
        }).unwrap().start_return_path_probe().unwrap()
        })
        .collect::<Vec<_>>();
    let selected = timeout(Duration::from_secs(10), async {
        while !probes.iter().all(|probe| probe.is_acknowledged().unwrap())
            || !outgoing.paths().iter().any(|p| p.is_selected() && matches!(p.remote_addr(), iroh::TransportAddr::Custom(p) if p.id() == 0x6d696f646174)) {
            sleep(Duration::from_millis(20)).await;
        }
    }).await;
    if selected.is_err() {
        for original in [&outgoing, &incoming] {
            eprintln!(
                "MIO239_MID1_PRECONDITION stable={} filters={:?} paths={:?}",
                original.stable_id(),
                original.connection().path_filter_stats(),
                original.paths()
            );
        }
    }
    selected.expect("original selects MID1 with fresh bidirectional return proof before business");
    let workspace = sender
        .request_terminal(receiver.address(), TerminalRequest::Create { workspace: None })
        .await
        .unwrap()["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    let attached = sender
        .attach_terminal(receiver.address(), workspace.clone(), 80, 24)
        .await
        .unwrap();
    let terminal_id = attached["id"].as_str().unwrap().to_owned();
    let result = AssertUnwindSafe(async {
        terminal_echo(sender, &terminal_id, 0).await;
        let terminal_before = [attachment(sender), attachment(receiver)];
        let expected = (0usize..128 * 1024 * 1024).map(|i| ((i * 31 + 17) % 251) as u8).collect::<Vec<_>>();
        let source = root.path().join("protected.bin");
        std::fs::write(&source, &expected).unwrap();
        let task = sender.send_file(receiver.address(), &source).await.unwrap();
        let stop = CancellationToken::new();
        let activity = async {
            let mut sequence = 1;
            while !stop.is_cancelled() {
                let pong = timeout(Duration::from_secs(5), sender.ping(receiver.address())).await.unwrap().unwrap();
                assert_eq!(pong["transport"]["connection"], originals[0]);
                terminal_echo(sender, &terminal_id, sequence).await;
                sequence += 1;
                sleep(Duration::from_millis(100)).await;
            }
            sequence
        };
        let transfer = async {
            let mut first_progress = None;
            let mut file_transport = None;
            let mut received_transport = None;
            let mut last_bytes = 0;
            let mut last_progress = Instant::now();
            timeout(Duration::from_secs(90), async {
                loop {
                    let status = file(sender, &task);
                    assert!(!status.state.terminal(), "file must remain active until switching: {status:?}");
                    if let Some(received) = receiver.file_tasks().into_iter().find(|f| f.id == task) {
                        if received.state == FileState::AwaitingApproval {
                            assert!(receiver.approve_file(&task).unwrap());
                        }
                        if received.bytes > last_bytes {
                            first_progress.get_or_insert(Instant::now());
                            last_progress = Instant::now();
                            last_bytes = received.bytes;
                            file_transport.get_or_insert(status.transport.unwrap());
                            received_transport.get_or_insert(received.transport.unwrap());
                        }
                    }
                    if first_progress.is_some() {
                        assert!(last_progress.elapsed() <= Duration::from_secs(2), "no valid-byte silence before switching");
                    }
                    if first_progress.is_some_and(|t| t.elapsed() >= Duration::from_secs(10)) { break; }
                    sleep(Duration::from_millis(20)).await;
                }
            }).await.unwrap();
            assert!(outgoing.paths().iter().any(|p| p.is_selected() && matches!(p.remote_addr(), iroh::TransportAddr::Custom(p) if p.id() == 0x6d696f646174)));
            let before = file(receiver, &task);
            let started = Instant::now();
            let cancel = CancellationToken::new();
            let repair = outgoing.repair_path_until(started + Duration::from_secs(5), cancel);
            tokio::pin!(repair);
            futures_util::future::poll_fn(|cx| {
                assert!(repair.as_mut().poll(cx).is_pending(), "protected control starts while TCP is faulted");
                std::task::Poll::Ready(())
            }).await;
            assert!(outgoing.paths().iter().any(|p| p.is_selected() && matches!(p.remote_addr(), iroh::TransportAddr::Custom(p) if p.id() == 0x6d696f646174)));
            release.store(true, Ordering::Release);
            let repaired = repair.await.expect("original five-second protected switch succeeds");
            let elapsed = started.elapsed();
            let after = file(receiver, &task);
            assert!(after.bytes > before.bytes, "bulk progresses during protected control: before={} after={}", before.bytes, after.bytes);
            assert!(elapsed < Duration::from_secs(5));
            let selected = tokio::time::timeout_at(started + Duration::from_secs(5), async {
                while !outgoing.paths().iter().any(|p| p.is_selected() && p.remote_addr() == &repaired.0 && p.stats().acknowledgment.is_some_and(|ack| ack.sent_at >= started.into_std())) {
                    sleep(Duration::from_millis(10)).await;
                }
            }).await;
            if selected.is_err() || !matches!(&repaired.0, iroh::TransportAddr::Custom(p) if p.id() != 0x6d696f646174) {
                for original in [&outgoing, &incoming] {
                    eprintln!("MIO239_SWITCH_STATE returned={repaired:?} elapsed_ms={} stable={} filters={:?} paths={:?}", started.elapsed().as_millis(), original.stable_id(), original.connection().path_filter_stats(), original.paths());
                }
            }
            selected.expect("repaired route is selected with a fresh ACK within the original five-second clock");
            assert!(matches!(&repaired.0, iroh::TransportAddr::Custom(p) if p.id() != 0x6d696f646174), "legal direct TCP wins: {repaired:?}");
            let complete = timeout(Duration::from_secs(120), async {
                loop {
                    let received = file(receiver, &task);
                    if received.bytes > last_bytes { last_bytes = received.bytes; last_progress = Instant::now(); }
                    let status = file(sender, &task);
                    if received.state.terminal() {
                        assert_eq!(received.state, FileState::Complete);
                        if status.state.terminal() { break status; }
                    } else {
                        assert!(last_progress.elapsed() <= Duration::from_secs(2), "no valid-byte silence after switching");
                    }
                    sleep(Duration::from_millis(20)).await;
                }
            }).await.unwrap();
            assert_eq!(complete.state, FileState::Complete);
            assert_eq!(complete.attempts, 1);
            assert_eq!(complete.resumed_bytes, 0);
            let initial = file_transport.unwrap();
            for field in ["connection", "stream"] { assert_eq!(initial[field], complete.transport.as_ref().unwrap()[field]); }
            assert_eq!(initial["connection"], originals[0]);
            let received = file(receiver, &task);
            assert_eq!(received.receipt, complete.receipt);
            let initial_receive = received_transport.unwrap();
            for field in ["connection", "stream"] { assert_eq!(initial_receive[field], received.transport.as_ref().unwrap()[field]); }
            assert_eq!(initial_receive["connection"], originals[1]);
            assert_eq!(std::fs::read(inbox.join(complete.receipt.as_ref().unwrap().saved_name.clone())).unwrap(), expected);
            for (node, before) in [sender, receiver].into_iter().zip(&terminal_before) {
                let after = attachment(node);
                assert_eq!(before["channel"], after["channel"]);
                for field in ["connection", "stream"] { assert_eq!(before["transport"][field], after["transport"][field]); }
            }
            assert_eq!(sender.test_member_connection(receiver.address().id).await.unwrap().stable_id(), originals[0]);
            assert_eq!(receiver.test_member_connection(sender.address().id).await.unwrap().stable_id(), originals[1]);
            let outer_after = [
                a.test_member_connection(c.address().id).await.unwrap().stable_id(),
                b.test_member_connection(c.address().id).await.unwrap().stable_id(),
                c.test_member_connection(a.address().id).await.unwrap().stable_id(),
                c.test_member_connection(b.address().id).await.unwrap().stable_id(),
            ];
            assert_eq!(outer_before, outer_after);
            println!("MIO239_PROTECTED_SWITCH bytes={} before={} after={} elapsed_ms={} inner={originals:?} outer={outer_after:?} path={:?} file_stream={}", complete.bytes, before.bytes, after.bytes, elapsed.as_millis(), repaired.0, initial["stream"]);
            stop.cancel();
        };
        let ((), echoes) = tokio::join!(transfer, activity);
        assert!(echoes >= 2);
    }).catch_unwind().await;
    // End only this fixture's owned tmux workspace, including failed assertions.
    let _ = sender.detach_terminal(&terminal_id).await;
    let _ = sender
        .request_terminal(receiver.address(), TerminalRequest::End { workspace })
        .await;
    a.close().await.unwrap();
    b.close().await.unwrap();
    c.close().await.unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

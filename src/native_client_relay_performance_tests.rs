//! Positive protected switching on normal file and terminal streams.
use super::*;
use crate::{
    file_transfer::{FileState, FileTaskStatus},
    resources::{LanDiscovery, ResourceConfig, ResourceTable},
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

async fn join(c: &NativeClient, path: &Path) -> NativeClient {
    let invitation = c
        .issue_precode(crate::service_policy::now() + 300, Some(1))
        .await
        .unwrap();
    let node =
        NativeClient::join_with_resources(path, &invitation, Ipv4Addr::LOCALHOST, configuration())
            .await
            .unwrap();
    assert_eq!(
        node.request_admission(&invitation).await.unwrap(),
        AdmissionStage::Complete
    );
    node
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
    let a = join(&c, &root.path().join("a")).await;
    let b = join(&c, &root.path().join("b")).await;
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
        .request_terminal(receiver.address(), TerminalRequest::Create)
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

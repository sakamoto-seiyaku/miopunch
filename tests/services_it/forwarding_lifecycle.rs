//! Real public forwarding futures, OS sockets and cancellation/drop ownership.
use crate::common::{grant_member_forward, spawn_local_relay_config};
use miocube_native::{
    forwarding::{Exchange, Protocol},
    manual_admission::AdmissionStage,
    native_client::{ClientError, NativeClient},
    resources::ResourceConfig,
    service_policy,
};
use std::{
    future::Future,
    net::Ipv4Addr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::Poll,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_guest_resources_preserve_local_allow_list_after_reopen() {
    use miocube_native::{native_network::NativeNetwork, service_policy::Service};
    let temp = tempfile::tempdir().expect("owned fixture");
    let root = temp.path();
    let (relay_server, relay, config) = spawn_local_relay_config(true).await;
    let target = TcpListener::bind("[::1]:0").await.unwrap();
    let provider = NativeClient::create_with_resources(
        root.join("provider"),
        Ipv4Addr::LOCALHOST,
        config.clone(),
    )
    .await
    .unwrap();
    let mut guest = None;
    let mut reopened = None;
    let result = async {
        provider.export_recovery_card_to(root.join("card"), Some("test-passphrase")).await?;
        provider.acknowledge_recovery_saved().await?;
        let target_address = target.local_addr()?;
        provider.enable_forwarding(Protocol::Tcp, vec![target_address]).await?;
        let expires = service_policy::now() + 180;
        if provider
            .issue_service_guest(provider.address(), Service::TcpForward, expires)
            .await
            .is_ok()
        {
            return Err("default policy allowed issuing a forwarding guest invitation".into());
        }
        provider.set_service_rule(
            provider.status().await.node.node_id,
            Service::TcpForward,
            None,
            service_policy::ServiceRule { guests: true, ..Default::default() },
        ).await?;
        let invitation = provider.issue_service_guest(provider.address(), Service::TcpForward, expires).await?;
        guest = Some(NativeClient::join_guest_with_resources(root.join("guest"), &invitation, Ipv4Addr::LOCALHOST, config.clone()).await?);
        let active = guest.as_ref().unwrap().redeem_guest().await?;
        let deadline = active["scope"]["expires"].clone();
        if active["stage"] != "GuestActive" { return Err("configured guest did not redeem".into()); }
        let guest_client = guest.as_ref().unwrap();
        let denied = tokio::time::timeout(
            Duration::from_secs(10),
            guest_client.forward_exchange(
                provider.address(),
                Exchange::Tcp { response_bytes: 1 },
                target_address,
                b"denied",
            ),
        )
        .await?;
        let denied_by_provider = denied.err().is_some_and(|error| {
            error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                error.kind() == std::io::ErrorKind::PermissionDenied
            })
        });
        if !denied_by_provider
            || tokio::time::timeout(Duration::from_millis(150), target.accept())
                .await
                .is_ok()
        {
            return Err("provider did not reject a bound guest without a target grant".into());
        }
        let peer = guest_client.status().await.node.node_id;
        let mut whitelist = provider.serve_whitelist();
        let rule_id = whitelist.rules()[0].id.clone();
        whitelist.allow_peer(&rule_id, peer)?;
        provider.set_serve_whitelist(whitelist).await?;
        guest.take().unwrap().close().await?;
        let node = NativeNetwork::open(root.join("guest")).await?;
        let saved = node.resource_configuration();
        node.close().await;
        if saved? != config { return Err("saved guest resource permissions changed".into()); }
        reopened = Some(NativeClient::open(root.join("guest"), Ipv4Addr::LOCALHOST).await?);
        let retained = reopened.as_ref().unwrap().redeem_guest().await?;
        let only_local_relays = reopened.as_ref().unwrap().address().addrs.iter().all(|address| match address {
            iroh::TransportAddr::Relay(url) => url.as_str() == relay,
            _ => true,
        });
        if retained["scope"]["expires"] != deadline || !only_local_relays { return Err("reopen changed guest deadline or relay allow-list".into()); }
        let guest_exchange = reopened.as_ref().unwrap().forward_exchange(
            provider.address(), Exchange::Tcp { response_bytes: 5 }, target_address, b"guest",
        );
        let serve = async {
            let (mut socket, _) = target.accept().await?;
            let mut request = [0; 5];
            socket.read_exact(&mut request).await?;
            if &request != b"guest" { return Err("guest target received wrong bytes".into()); }
            socket.write_all(b"reply").await?;
            Ok::<_, ClientError>(())
        };
        let (response, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::try_join!(guest_exchange, serve)
        }).await??;
        if response.as_slice() != b"reply" {
            return Err("whitelisted guest did not receive the target reply".into());
        }
        check_bounded_delivery(reopened.as_ref().unwrap(), &provider, &target).await?;
        check_guest_stream_idle(reopened.as_ref().unwrap(), &provider, &target).await?;
        eprintln!("configured-guest saved_exact_resource_policy=true reopened_same_deadline=true no_public_relay_hint={only_local_relays}");
        Ok::<_, ClientError>(())
    }.await;
    let mut cleanup_errors = Vec::new();
    if let Some(guest) = guest {
        if let Err(error) = guest.close().await {
            cleanup_errors.push(format!("guest: {error}"));
        }
    }
    if let Some(reopened) = reopened {
        if let Err(error) = reopened.close().await {
            cleanup_errors.push(format!("reopened: {error}"));
        }
    }
    if let Err(error) = provider.close().await {
        cleanup_errors.push(format!("provider: {error}"));
    }
    let _ = relay_server.shutdown().await;
    drop(target);
    assert!(
        result.is_ok() && cleanup_errors.is_empty(),
        "configured guest business={result:?}; cleanup={cleanup_errors:?}"
    );
}

async fn check_guest_stream_idle(
    guest: &NativeClient,
    provider: &NativeClient,
    listener: &TcpListener,
) -> Result<(), ClientError> {
    use tokio::time::{Instant, sleep, timeout};

    async fn relay_byte(
        from: &mut TcpStream,
        to: &mut TcpStream,
        byte: u8,
    ) -> Result<(), ClientError> {
        timeout(Duration::from_secs(5), async {
            from.write_all(&[byte]).await?;
            let mut observed = [0];
            to.read_exact(&mut observed).await?;
            assert_eq!(observed, [byte]);
            Ok::<_, ClientError>(())
        })
        .await?
    }

    async fn one_way_then_reverse(
        from: &mut TcpStream,
        to: &mut TcpStream,
    ) -> Result<(), ClientError> {
        let started = Instant::now();
        let mut sequence = 0u8;
        loop {
            relay_byte(from, to, sequence).await?;
            if started.elapsed() > Duration::from_secs(62) {
                break;
            }
            sequence = sequence.wrapping_add(1);
            sleep(Duration::from_secs(1)).await;
        }
        relay_byte(to, from, b'R').await
    }

    let serving = guest
        .start_forwarding(
            provider.address(),
            Protocol::Tcp,
            listener.local_addr()?,
            (Ipv4Addr::LOCALHOST, 0).into(),
        )
        .await?;
    let address = serving["listen"].as_str().ok_or("guest listener address")?;
    let mut peers = Vec::new();
    for _ in 0..3 {
        let started = Instant::now();
        let app = TcpStream::connect(address).await?;
        let (target, _) = timeout(Duration::from_secs(10), listener.accept()).await??;
        peers.push((app, target, started));
    }
    let (mut idle_app, mut idle_target, idle_since) = peers.pop().unwrap();
    let (mut incoming_app, mut incoming_target, _) = peers.pop().unwrap();
    let (mut outgoing_app, mut outgoing_target, _) = peers.pop().unwrap();
    timeout(Duration::from_secs(75), async {
        tokio::try_join!(
            one_way_then_reverse(&mut incoming_target, &mut incoming_app),
            one_way_then_reverse(&mut outgoing_app, &mut outgoing_target),
            async {
                // A quiet stream must still expire without stopping the listener.
                let mut to_app = Vec::new();
                let mut to_target = Vec::new();
                tokio::try_join!(
                    idle_app.read_to_end(&mut to_app),
                    idle_target.read_to_end(&mut to_target),
                )?;
                assert!(to_app.is_empty() && to_target.is_empty());
                assert!(idle_since.elapsed() >= Duration::from_secs(60));
                Ok::<_, ClientError>(())
            },
        )
    })
    .await??;

    // FIN one leg of a live stream, then deliver data on the other leg.
    outgoing_app.shutdown().await?;
    let mut tail = Vec::new();
    timeout(
        Duration::from_secs(5),
        outgoing_target.read_to_end(&mut tail),
    )
    .await??;
    assert!(tail.is_empty());
    relay_byte(&mut outgoing_target, &mut outgoing_app, b'F').await?;

    let id = serving["id"].as_str().ok_or("guest listener ID")?;
    guest.stop_forwarding(id).await?;
    let mut to_app = Vec::new();
    let mut to_target = Vec::new();
    timeout(Duration::from_secs(5), async {
        tokio::try_join!(
            incoming_app.read_to_end(&mut to_app),
            incoming_target.read_to_end(&mut to_target),
        )
    })
    .await??;
    assert!(to_app.is_empty() && to_target.is_empty());
    assert!(TcpStream::connect(address).await.is_err());
    Ok(())
}

async fn check_bounded_delivery(
    client: &NativeClient,
    provider: &NativeClient,
    listener: &TcpListener,
) -> Result<(), ClientError> {
    let target = listener.local_addr()?;
    let payload = vec![0x5a; miocube_native::forwarding::MAX_EXCHANGE];
    for greeting in [b"".as_slice(), b"!"] {
        let operation = Exchange::Tcp {
            response_bytes: greeting.len(),
        };
        // The target sends everything before reading. Even a complete reply
        // cannot stand in for delivery of the request and its FIN.
        tokio::time::timeout(Duration::from_secs(10), async {
            let exchange = client.forward_exchange(provider.address(), operation, target, &payload);
            let serve = async {
                let (mut socket, _) = listener.accept().await?;
                socket.write_all(greeting).await?;
                tokio::time::sleep(Duration::from_millis(50)).await;
                let mut received = Vec::new();
                socket.read_to_end(&mut received).await?;
                Ok::<_, ClientError>(received)
            };
            let (response, received) = tokio::try_join!(exchange, serve)?;
            if response != greeting || received != payload {
                return Err("bounded exchange changed the greeting or request".into());
            }
            Ok::<_, ClientError>(())
        })
        .await??;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn member_bounded_exchange_delivers_request_and_fin_after_an_early_reply() {
    let temp = tempfile::tempdir().unwrap();
    let (relay, _, config) = spawn_local_relay_config(true).await;
    let mut pair = Pair::create(temp.path(), config).await.unwrap();
    let result = async {
        let provider = pair.provider.as_ref().unwrap();
        let consumer = pair.consumer.as_ref().unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let target = listener.local_addr()?;
        grant_member_forward(
            provider,
            Protocol::Tcp,
            target,
            consumer.status().await.node.node_id,
        )
        .await?;
        provider
            .enable_forwarding(Protocol::Tcp, vec![target])
            .await?;
        check_bounded_delivery(consumer, provider, &listener).await
    }
    .await;
    let cleanup = pair.close().await;
    let _ = relay.shutdown().await;
    assert!(
        result.is_ok() && cleanup.is_ok(),
        "member delivery={result:?}; cleanup={cleanup:?}"
    );
}

fn check_reopened_node(
    context: &str,
    predicates: &[(&str, bool)],
    cleanup: Result<(), ClientError>,
) -> Result<(), ClientError> {
    if predicates.iter().any(|(_, passed)| !passed) || cleanup.is_err() {
        return Err(
            format!("{context}: predicates={predicates:?}; reopened_cleanup={cleanup:?}").into(),
        );
    }
    Ok(())
}

#[test]
fn reopened_failures_retain_independent_invariants_and_cleanup() {
    // Pure result values only: no NativeClient, runtime, network or OS socket.
    let predicates = [
        ("same_identity", false),
        ("no_target_effect", false),
        ("owners_zero", true),
    ];
    let error = check_reopened_node("fixture", &predicates, Err("cleanup-sentinel".into()))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("same_identity\", false")
            && error.contains("no_target_effect\", false")
            && error.contains("owners_zero\", true")
    );
    assert!(error.contains("cleanup-sentinel"));
    let business = check_reopened_node("fixture", &predicates, Ok(()))
        .unwrap_err()
        .to_string();
    assert!(business.contains("same_identity") && business.contains("reopened_cleanup=Ok(())"));
    let cleanup = check_reopened_node(
        "fixture",
        &[("same_identity", true)],
        Err("cleanup-only".into()),
    )
    .unwrap_err()
    .to_string();
    assert!(cleanup.contains("same_identity\", true") && cleanup.contains("cleanup-only"));
    assert!(
        check_reopened_node(
            "fixture",
            &[("same_identity", true), ("no_target_effect", true)],
            Ok(())
        )
        .is_ok()
    );
}

struct Pair {
    provider: Option<NativeClient>,
    consumer: Option<Arc<NativeClient>>,
}
impl Pair {
    async fn create(root: &std::path::Path, config: ResourceConfig) -> Result<Self, ClientError> {
        let mut pair = Self {
            provider: Some(
                NativeClient::create_with_resources(
                    root.join("provider"),
                    Ipv4Addr::LOCALHOST,
                    config.clone(),
                )
                .await?,
            ),
            consumer: None,
        };
        let setup = async {
            let provider = pair.provider.as_ref().unwrap();
            provider
                .export_recovery_card_to(root.join("card"), Some("test-passphrase"))
                .await?;
            provider.acknowledge_recovery_saved().await?;
            let invitation = provider
                .issue_precode(service_policy::now() + 600, Some(1))
                .await?;
            pair.consumer = Some(Arc::new(
                NativeClient::join_with_resources(
                    root.join("consumer"),
                    &invitation,
                    Ipv4Addr::LOCALHOST,
                    config,
                )
                .await?,
            ));
            if pair
                .consumer
                .as_ref()
                .unwrap()
                .request_admission(&invitation)
                .await?
                != AdmissionStage::Complete
            {
                return Err("real admission incomplete".into());
            }
            provider
                .sync_services(pair.consumer.as_ref().unwrap().address())
                .await?;
            Ok::<_, ClientError>(())
        }
        .await;
        if let Err(primary) = setup {
            let cleanup = pair.close().await;
            return Err(format!("pair setup={primary}; cleanup={cleanup:?}").into());
        }
        Ok(pair)
    }
    async fn close(&mut self) -> Result<(), ClientError> {
        let mut failures = Vec::new();
        if let Some(consumer) = self.consumer.take() {
            match Arc::try_unwrap(consumer) {
                Ok(consumer) => {
                    if let Err(error) = consumer.close().await {
                        failures.push(format!("consumer: {error}"));
                    }
                }
                Err(_) => failures.push("consumer owner still shared".to_owned()),
            }
        }
        if let Some(provider) = self.provider.take() {
            if let Err(error) = provider.close().await {
                failures.push(format!("provider: {error}"));
            }
        }
        if !failures.is_empty() {
            return Err(format!("owned SDK cleanup: {failures:?}").into());
        }
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_pending_forward_can_cancel_drop_and_reopen_without_late_effect() {
    let temp = tempfile::tempdir().expect("owned fixture");
    let root = temp.path();
    let (relay_server, _, config) = spawn_local_relay_config(true).await;
    let mut pair = Pair::create(root, config)
        .await
        .expect("real fresh admitted SDK pair");
    let listener = TcpListener::bind("[::1]:0").await.unwrap();
    let target = listener.local_addr().unwrap();
    let bytes_seen = Arc::new(AtomicUsize::new(0));
    let (finish, mut stop) = tokio::sync::oneshot::channel();
    let server_bytes = bytes_seen.clone();
    let server = tokio::spawn(async move {
        let mut handlers = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                _ = &mut stop => break,
                joined = handlers.join_next(), if !handlers.is_empty() => {
                    if !matches!(joined, Some(Ok(Ok(())))) { return Err("owned target handler failed"); }
                },
                accepted = listener.accept(), if handlers.len() < 16 => {
                    let (mut socket, _) = accepted.map_err(|_| "owned target accept failed")?;
                    let seen = server_bytes.clone();
                    handlers.spawn(async move {
                        let mut bytes = [0u8; 1024];
                        loop {
                            let count = socket.read(&mut bytes).await.map_err(|_| "owned target read failed")?;
                            if count == 0 { return Ok::<_, &'static str>(()); }
                            seen.fetch_add(count, Ordering::SeqCst);
                            socket.write_all(&bytes[..count]).await.map_err(|_| "owned target write failed")?;
                        }
                    });
                }
            }
        }
        handlers.abort_all();
        while handlers.join_next().await.is_some() {}
        Ok(())
    });
    let result = async {
        let provider = pair.provider.as_ref().unwrap();
        let consumer = pair.consumer.as_ref().unwrap().clone();
        grant_member_forward(provider, Protocol::Tcp, target, consumer.status().await.node.node_id).await?;
        provider.enable_forwarding(Protocol::Tcp, vec![target]).await?;
        let address = provider.address();
        let (notice, observed) = tokio::sync::oneshot::channel();
        let starting = {
            let consumer = consumer.clone();
            let address = address.clone();
            tokio::spawn(async move {
                let future = consumer.forward_exchange(address, Exchange::Tcp { response_bytes: 15 }, target, b"pending-forward");
                tokio::pin!(future);
                let mut notice = Some(notice);
                std::future::poll_fn(|context| {
                    let result = future.as_mut().poll(context);
                    if result.is_pending() { if let Some(notice) = notice.take() { let _ = notice.send(()); } }
                    result
                }).await
            })
        };
        let actual_pending = observed.await.is_ok() && !starting.is_finished();
        let status = consumer.forwarding_status();
        let flow = status["flows"].as_array().and_then(|flows| flows.first()).and_then(|flow| flow["id"].as_str()).map(str::to_owned);
        let cancellation = if let Some(flow) = flow { consumer.cancel_forwarding_flow(&flow).await } else { Err("pending flow not observable".into()) };
        let first = starting.await.map_err(|_| "public exchange task failed")?;
        let cancelled_cleanly = cancellation.is_ok() && first.is_err() && consumer.forwarding_status()["active_flows"] == 0 && bytes_seen.load(Ordering::SeqCst) == 0;
        eprintln!("forward-cancel actual_future_pending={actual_pending} joined_no_late_target_effect={cancelled_cleanly}");
        if !actual_pending || !cancelled_cleanly { return Err("pending public cancellation invariant failed".into()); }
        // Cancellation uses the SDK's existing per-peer contact backoff. Wait
        // its known first/second budget before the next distinct operation.
        tokio::time::sleep(Duration::from_millis(2050)).await;
        let mut future = Box::pin(consumer.forward_exchange(address.clone(), Exchange::Tcp { response_bytes: 15 }, target, b"dropped-forward"));
        let pending_drop = std::future::poll_fn(|context| Poll::Ready(future.as_mut().poll(context).is_pending())).await;
        let owned_before_drop = consumer.forwarding_status()["active_flows"] == 1;
        drop(future);
        let dropped_cleanly = consumer.forwarding_status()["active_flows"] == 0 && bytes_seen.load(Ordering::SeqCst) == 0;
        eprintln!("forward-future-drop actual_future_pending={pending_drop} owned_before_drop={owned_before_drop} no_late_effect={dropped_cleanly}");
        if !pending_drop || !owned_before_drop || !dropped_cleanly { return Err("dropped pending public operation retained an owner".into()); }
        tokio::time::sleep(Duration::from_millis(2050)).await;
        let reply = consumer.forward_exchange(address.clone(), Exchange::Tcp { response_bytes: 12 }, target, b"after-cancel").await?;
        if reply != b"after-cancel" { return Err("same normal operation did not recover".into()); }
        eprintln!("forward-after-cancel same_operation_exact=true target_bytes={}", bytes_seen.load(Ordering::SeqCst));
        // Exercise dropping the host while a healthy listener flow has an
        // actual Pending application read. The provider stays online/enabled.
        drop(consumer);
        let consumer = pair.consumer.as_ref().unwrap();
        let identity = consumer.status().await.node.node_id;
        let forwarding = consumer.start_forwarding(address, Protocol::Tcp, target, "[::1]:0".parse()?).await?;
        let local: std::net::SocketAddr = forwarding["listen"].as_str().ok_or("missing listen address")?.parse()?;
        let mut app = TcpStream::connect(local).await?;
        app.write_all(b"owned-pending-listener").await?;
        let mut echo = [0u8; 22];
        tokio::time::timeout(Duration::from_secs(75), app.read_exact(&mut echo)).await??;
        if &echo != b"owned-pending-listener" { return Err("active listener precondition failed".into()); }
        let pending_state = consumer.forwarding_status();
        let transport_ready = !pending_state["flows"][0]["transport"].is_null();
        let mut end = [0u8; 1];
        let mut reading = Box::pin(app.read(&mut end));
        let read_pending = std::future::poll_fn(|context| Poll::Ready(reading.as_mut().poll(context).is_pending())).await;
        drop(reading);
        let before = bytes_seen.load(Ordering::SeqCst);
        eprintln!("forward-host-drop-before transport_ready={transport_ready} actual_read_pending={read_pending} target_bytes={before}");
        eprintln!("forward-host-owner strong_before_drop={}", Arc::strong_count(consumer));
        let weak = Arc::downgrade(consumer);
        drop(pair.consumer.take());
        eprintln!("forward-host-owner strong_after_drop={} provider={}", weak.strong_count(), provider.forwarding_status());
        let closed = match tokio::time::timeout(Duration::from_secs(5), app.read(&mut end)).await.map_err(|_| "host drop local application socket remained open")? {
            Ok(0) => true,
            Err(failure) if matches!(failure.kind(), std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::BrokenPipe) => true,
            Err(failure) => return Err(failure.into()),
            Ok(_) => false,
        };
        drop(app);
        eprintln!("forward-host-local-closed provider={}", provider.forwarding_status());
        tokio::time::timeout(Duration::from_secs(5), async {
            while provider.forwarding_status()["active_flows"] != 0 { tokio::task::yield_now().await; }
        }).await.map_err(|_| "host drop provider flow remained active")?;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let reopened = NativeClient::open(root.join("consumer"), Ipv4Addr::UNSPECIFIED).await?;
        let same_identity = reopened.status().await.node.node_id == identity;
        let reopened_status = reopened.forwarding_status();
        let flows_zero = reopened_status["active_flows"] == 0;
        let no_listeners = reopened_status["listeners"].as_array().is_some_and(Vec::is_empty);
        let reopening_cleanup = reopened.close().await;
        let drop_no_effect = bytes_seen.load(Ordering::SeqCst) == before;
        let retained = same_identity && flows_zero && no_listeners;
        eprintln!("forward-host-drop transport_ready={transport_ready} actual_read_pending={read_pending} local_socket_closed={closed} retained_identity_no_listener={retained} no_target_effect={drop_no_effect}");
        check_reopened_node("consumer host drop", &[("transport_ready", transport_ready), ("actual_read_pending", read_pending),
            ("local_socket_closed", closed), ("same_identity", same_identity), ("flows_zero", flows_zero),
            ("no_listeners", no_listeners), ("no_target_effect", drop_no_effect)], reopening_cleanup)?;
        Ok::<_, ClientError>(())
    }.await;
    // Preserve the primary result, then attempt every other owned cleanup.
    let sdk_cleanup = pair.close().await;
    let _ = finish.send(());
    let target_cleanup = server.await;
    let _ = relay_server.shutdown().await;
    assert!(
        result.is_ok() && sdk_cleanup.is_ok() && matches!(target_cleanup, Ok(Ok(()))),
        "public lifecycle business={result:?}; sdk_cleanup={sdk_cleanup:?}; target_cleanup={target_cleanup:?}"
    );
}

#[cfg(feature = "nat-lab-test-hooks")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_cuts_keep_one_half_closed_target_until_revocation() {
    let temp = tempfile::tempdir().unwrap();
    let (relay, _, config) = spawn_local_relay_config(true).await;
    let mut pair = Pair::create(temp.path(), config).await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(15), async {
        let provider = pair.provider.as_ref().unwrap();
        let consumer = pair.consumer.as_ref().unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let target = listener.local_addr()?;
        let revision = grant_member_forward(
            provider,
            Protocol::Tcp,
            target,
            consumer.status().await.node.node_id,
        )
        .await?;
        provider
            .enable_forwarding(Protocol::Tcp, vec![target])
            .await?;
        consumer.sync_services(provider.address()).await?;
        let forward = consumer
            .start_forwarding(
                provider.address(),
                Protocol::Tcp,
                target,
                (Ipv4Addr::LOCALHOST, 0).into(),
            )
            .await?;
        let mut app = TcpStream::connect(forward["listen"].as_str().unwrap()).await?;
        let (mut socket, _) = listener.accept().await?;
        app.write_all(b"request").await?;
        app.shutdown().await?;
        let mut request = Vec::new();
        socket.read_to_end(&mut request).await?;
        assert_eq!(request, b"request");

        let original = provider.forwarding_status()["flows"][0].clone();
        let id = original["id"].as_str().unwrap();
        for byte in [b'a', b'b'] {
            let previous = provider.forwarding_status()["flows"][0]["transport"].clone();
            let snapshots = consumer.test_forward_reconciliation().0;
            assert!(provider.test_interrupt_forward_control(id));
            while consumer.test_forward_reconciliation().0 == snapshots {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            socket.write_all(&[byte]).await?;
            let mut reply = [0];
            app.read_exact(&mut reply).await?;
            assert_eq!(reply, [byte]);
            let current = provider.forwarding_status()["flows"][0].clone();
            assert_eq!(current["id"], original["id"]);
            assert_eq!(current["channel"], original["channel"]);
            assert_ne!(
                current["transport"]["control_stream"],
                previous["control_stream"]
            );
        }

        // Hold the next replacement mid-reconciliation, then revoke its owner.
        provider.test_pause_forward_reconciliation(true);
        let snapshots = consumer.test_forward_reconciliation().0;
        assert!(provider.test_interrupt_forward_control(id));
        while consumer.test_forward_reconciliation().0 == snapshots {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        provider
            .set_service_rule(
                provider.status().await.node.node_id,
                service_policy::Service::TcpForward,
                Some(revision),
                service_policy::ServiceRule::default(),
            )
            .await?;
        let mut tail = Vec::new();
        app.read_to_end(&mut tail).await?;
        assert!(tail.is_empty(), "replayed response: {tail:?}");
        while provider.forwarding_status()["active_flows"] != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(150), listener.accept())
                .await
                .is_err()
        );
        Ok::<_, ClientError>(())
    })
    .await;
    let cleanup = pair.close().await;
    let _ = relay.shutdown().await;
    assert!(
        matches!(result, Ok(Ok(()))) && cleanup.is_ok(),
        "TCP recovery={result:?}; cleanup={cleanup:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_drop_at_capacity_closes_both_sockets_without_late_effect() {
    let temp = tempfile::tempdir().expect("owned fixture");
    let root = temp.path();
    let (relay_server, _, config) = spawn_local_relay_config(true).await;
    let mut pair = Pair::create(root, config)
        .await
        .expect("real fresh admitted SDK pair");
    let target = TcpListener::bind("[::1]:0").await.unwrap();
    let address = target.local_addr().unwrap();
    let bytes = Arc::new(AtomicUsize::new(0));
    let target_closed = Arc::new(AtomicUsize::new(0));
    let seen = bytes.clone();
    let closed = target_closed.clone();
    let (finish, mut stop) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut handlers = JoinSet::new();
        let mut failed = false;
        loop {
            tokio::select! {
                biased;
                _ = &mut stop => break,
                result = handlers.join_next(), if !handlers.is_empty() => {
                    failed |= !matches!(result, Some(Ok(Ok(()))));
                },
                accepted = target.accept(), if handlers.len() < 16 => {
                    let (mut socket, _) = accepted.map_err(|_| "target accept failed")?;
                    let seen = seen.clone();
                    let closed = closed.clone();
                    handlers.spawn(async move {
                        let mut data = [0u8; 1];
                        socket.read_exact(&mut data).await.map_err(|_| "target initial read failed")?;
                        seen.fetch_add(1, Ordering::SeqCst);
                        socket.write_all(&data).await.map_err(|_| "target initial echo failed")?;
                        match socket.read(&mut data).await {
                            Ok(0) => {},
                            Err(error) if matches!(error.kind(), std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted) => {},
                            _ => return Err("target received a late byte or unexpected closure"),
                        }
                        closed.fetch_add(1, Ordering::SeqCst);
                        Ok::<_, &'static str>(())
                    });
                }
            }
        }
        handlers.abort_all();
        while let Some(result) = handlers.join_next().await {
            if !matches!(result, Ok(Ok(())))
                && !matches!(result, Err(ref error) if error.is_cancelled())
            {
                failed = true;
            }
        }
        if failed {
            return Err("target handler failed");
        }
        Ok::<_, &'static str>(())
    });
    let result = async {
        let provider = pair.provider.as_ref().unwrap();
        let identity = provider.status().await.node.node_id;
        let consumer = pair.consumer.as_ref().unwrap();
        grant_member_forward(provider, Protocol::Tcp, address, consumer.status().await.node.node_id).await?;
        provider.enable_forwarding(Protocol::Tcp, vec![address]).await?;
        let listener = consumer.start_forwarding(provider.address(), Protocol::Tcp, address, "[::1]:0".parse()?).await?;
        let local: std::net::SocketAddr = listener["listen"].as_str().ok_or("missing local listener")?.parse()?;
        let mut applications = Vec::new();
        for index in 0..16u8 {
            let mut app = TcpStream::connect(local).await?;
            app.write_all(&[index]).await?;
            let mut echo = [0u8; 1];
            tokio::time::timeout(Duration::from_secs(75), app.read_exact(&mut echo)).await??;
            if echo != [index] { return Err("capacity application echo changed".into()); }
            let mut end = [0u8; 1];
            let mut reading = Box::pin(app.read(&mut end));
            let pending = std::future::poll_fn(|context| Poll::Ready(reading.as_mut().poll(context).is_pending())).await;
            drop(reading);
            if !pending { return Err("capacity app was not healthy and Pending".into()); }
            applications.push(app);
        }
        let status = provider.forwarding_status();
        if status["active_flows"] != 16 || status["provider_workers"] != 16 || bytes.load(Ordering::SeqCst) != 16 { return Err("full provider receiver premise failed".into()); }
        eprintln!("provider-drop full_real_pending=16 active_flows={} provider_workers={}", status["active_flows"], status["provider_workers"]);
        drop(pair.provider.take());
        let drop_started = std::time::Instant::now();
        let mut application_close = Box::pin(async {
            for app in &mut applications {
                let mut end = [0u8; 1];
                match app.read(&mut end).await {
                    Ok(0) => {},
                    Err(error) if matches!(error.kind(), std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted) => {},
                    _ => return Err::<_, ClientError>("provider drop left a live or nonempty application".into()),
                }
            }
            Ok(())
        });
        match tokio::time::timeout(Duration::from_secs(5), &mut application_close).await {
            Ok(result) => result?,
            Err(_) => {
                eprintln!("provider-drop-at5 same_sockets_retained=true target_closed={} target_bytes={} consumer={}", target_closed.load(Ordering::SeqCst), bytes.load(Ordering::SeqCst), consumer.forwarding_status());
                let late = tokio::time::timeout(Duration::from_secs(65), &mut application_close).await;
                eprintln!("provider-drop-late elapsed={} same_operation={late:?} target_closed={} consumer={}", drop_started.elapsed().as_secs_f64(), target_closed.load(Ordering::SeqCst), consumer.forwarding_status());
                return Err("provider drop application close phase timed out at original five-second bound".into());
            }
        }
        drop(application_close);
        drop(applications);
        tokio::time::timeout(Duration::from_secs(5), async {
            while consumer.forwarding_status()["active_flows"] != 0 || target_closed.load(Ordering::SeqCst) != 16 { tokio::task::yield_now().await; }
        }).await.map_err(|_| "provider drop target/consumer phase timed out")?;
        consumer.stop_forwarding(listener["id"].as_str().ok_or("missing listener id")?).await?;
        let reopened = NativeClient::open(root.join("provider"), Ipv4Addr::LOCALHOST).await?;
        let same_identity = reopened.status().await.node.node_id == identity;
        let reopened_status = reopened.forwarding_status();
        let flows_zero = reopened_status["active_flows"] == 0;
        let workers_zero = reopened_status["provider_workers"] == 0;
        let reopening_cleanup = reopened.close().await;
        check_reopened_node("provider host drop", &[("same_identity", same_identity), ("flows_zero", flows_zero),
            ("workers_zero", workers_zero), ("no_target_effect", bytes.load(Ordering::SeqCst) == 16)], reopening_cleanup)?;
        eprintln!("provider-drop applications_closed=16 targets_closed=16 consumer_flows=0 reopened_same_identity=true reopened_workers=0 target_bytes=16");
        Ok::<_, ClientError>(())
    }.await;
    let sdk_cleanup = pair.close().await;
    let _ = finish.send(());
    let target_cleanup = server.await;
    let _ = relay_server.shutdown().await;
    assert!(
        result.is_ok() && sdk_cleanup.is_ok() && matches!(target_cleanup, Ok(Ok(()))),
        "capacity drop business={result:?}; sdk_cleanup={sdk_cleanup:?}; target_cleanup={target_cleanup:?}"
    );
}

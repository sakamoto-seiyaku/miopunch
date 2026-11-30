//! Public ordinary iroh consumer: bootstrap clones use independent polling handles.
#![allow(dead_code)]
include!("path_guard_consumers/ordinary.rs");

#[derive(Debug, Default)]
struct CloneCalls {
    independent: AtomicU64,
    original_sends: AtomicU64,
    independent_sends: AtomicU64,
}

#[derive(Debug, Default)]
struct HeldBootstrap {
    hold: std::sync::atomic::AtomicBool,
    invalid: std::sync::atomic::AtomicBool,
    pending: AtomicU64,
    cancelled: AtomicU64,
    active_clones: AtomicU64,
    wake: futures_util::task::AtomicWaker,
    owners: Mutex<Vec<std::sync::Weak<()>>>,
    deny_resource_on_valid: Mutex<Option<Arc<std::sync::atomic::AtomicBool>>>,
    withdrawn: Mutex<Vec<CustomAddr>>,
    bootstrap_pending_paths: Mutex<Vec<CustomAddr>>,
    bootstrap_cancelled_paths: Mutex<Vec<CustomAddr>>,
}

#[derive(Debug)]
struct IndependentCarrier {
    carrier: Arc<LegacyCarrier>,
    calls: Arc<CloneCalls>,
    held: Option<Arc<HeldBootstrap>>,
}

#[derive(Debug)]
struct IndependentEndpoint {
    inner: Box<dyn CustomEndpoint>,
    calls: Arc<CloneCalls>,
    held: Option<Arc<HeldBootstrap>>,
}

#[derive(Debug)]
struct IndependentSender {
    inner: Arc<dyn CustomSender>,
    calls: Arc<CloneCalls>,
    cloned: bool,
    held: Option<Arc<HeldBootstrap>>,
    owner: std::sync::Weak<()>,
    _lifetime: Option<Arc<()>>,
}

impl CustomTransport for IndependentCarrier {
    fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
        Ok(Box::new(IndependentEndpoint {
            inner: self.carrier.bind()?,
            calls: self.calls.clone(),
            held: self.held.clone(),
        }))
    }
}

impl CustomEndpoint for IndependentEndpoint {
    fn watch_local_addrs(&self) -> n0_watcher::Direct<Vec<CustomAddr>> {
        self.inner.watch_local_addrs()
    }
    fn create_sender(&self) -> Arc<dyn CustomSender> {
        let owner = Arc::new(());
        Arc::new(IndependentSender {
            inner: self.inner.create_sender(),
            calls: self.calls.clone(),
            cloned: false,
            held: self.held.clone(),
            owner: Arc::downgrade(&owner),
            _lifetime: Some(owner),
        })
    }
    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        metas: &mut [noq::udp::RecvMeta],
        infos: &mut [RecvInfo],
    ) -> Poll<io::Result<usize>> {
        self.inner.poll_recv(cx, bufs, metas, infos)
    }
}

impl CustomSender for IndependentSender {
    fn independent_sender(&self) -> Option<Arc<dyn CustomSender>> {
        self.calls.independent.fetch_add(1, Ordering::SeqCst);
        if let Some(held) = &self.held {
            held.active_clones.fetch_add(1, Ordering::SeqCst);
            let mut owners = held.owners.lock().unwrap();
            if !owners.iter().any(|owner| owner.ptr_eq(&self.owner)) {
                owners.push(self.owner.clone());
            }
        }
        Some(Arc::new(Self {
            inner: self.inner.clone(),
            calls: self.calls.clone(),
            cloned: true,
            held: self.held.clone(),
            owner: self.owner.clone(),
            _lifetime: None,
        }))
    }
    fn is_valid_send_addr(&self, addr: &CustomAddr) -> bool {
        if let Some(held) = &self.held {
            if held.invalid.load(Ordering::SeqCst) || held.withdrawn.lock().unwrap().contains(addr)
            {
                return false;
            }
            if let Some(allowed) = held.deny_resource_on_valid.lock().unwrap().take() {
                allowed.store(false, Ordering::SeqCst);
            }
        }
        self.inner.is_valid_send_addr(addr)
    }
    fn cancel_pending(&self, remote: &CustomAddr, local: Option<&CustomAddr>) {
        if let Some(held) = &self.held {
            held.wake.take();
            held.cancelled.fetch_add(1, Ordering::SeqCst);
            if self.cloned {
                held.bootstrap_pending_paths
                    .lock()
                    .unwrap()
                    .retain(|path| path != remote);
                held.bootstrap_cancelled_paths
                    .lock()
                    .unwrap()
                    .push(remote.clone());
            }
        }
        self.inner.cancel_pending(remote, local);
    }
    fn poll_send(
        &self,
        cx: &mut Context<'_>,
        dst: &CustomAddr,
        src: Option<&CustomAddr>,
        transmit: &Transmit<'_>,
    ) -> Poll<io::Result<()>> {
        if let Some(held) = &self.held
            && held.hold.load(Ordering::SeqCst)
        {
            held.wake.register(cx.waker());
            held.pending.fetch_add(1, Ordering::SeqCst);
            if self.cloned {
                let mut paths = held.bootstrap_pending_paths.lock().unwrap();
                if !paths.contains(dst) {
                    paths.push(dst.clone());
                }
            }
            return Poll::Pending;
        }
        let calls = if self.cloned {
            &self.calls.independent_sends
        } else {
            &self.calls.original_sends
        };
        calls.fetch_add(1, Ordering::SeqCst);
        self.inner.poll_send(cx, dst, src, transmit)
    }
}

#[tokio::test]
async fn withdrawing_one_bootstrap_path_releases_it_while_another_path_and_owner_stay_pending() {
    let held = Arc::new(HeldBootstrap::default());
    held.hold.store(true, Ordering::SeqCst);
    let builder = || {
        Endpoint::builder(presets::Minimal)
            .portmapper_config(PortmapperConfig::Disabled)
            .clear_ip_transports()
            .clear_relay_transports()
    };
    let a = builder()
        .add_custom_transport(Arc::new(IndependentCarrier {
            carrier: LegacyCarrier::new(),
            calls: Arc::new(CloneCalls::default()),
            held: Some(held.clone()),
        }))
        .bind()
        .await
        .unwrap();
    let first = LegacyCarrier::new();
    let second = LegacyCarrier::new();
    let first_address = custom(first.address);
    let second_address = custom(second.address);
    let b = builder()
        .alpns(vec![ALPN.to_vec()])
        .add_custom_transport(first)
        .add_custom_transport(second)
        .bind()
        .await
        .unwrap();
    let target = EndpointAddr::new(b.id()).with_addrs([
        TransportAddr::Custom(first_address.clone()),
        TransportAddr::Custom(second_address.clone()),
    ]);
    let dialing = a.clone();
    let attempt = tokio::spawn(async move { dialing.connect(target, ALPN).await });
    tokio::time::timeout(Duration::from_secs(1), async {
        while !held
            .bootstrap_pending_paths
            .lock()
            .unwrap()
            .contains(&first_address)
            || !held
                .bootstrap_pending_paths
                .lock()
                .unwrap()
                .contains(&second_address)
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("both real first-flight paths are waiting for carrier capacity");
    let owners = held.owners.lock().unwrap().clone();
    assert!(owners.iter().any(|owner| owner.upgrade().is_some()));
    held.withdrawn.lock().unwrap().push(first_address.clone());
    // The biased actor inbox handles this message and rebuilds bootstrap_paths
    // before repolling the existing wait item. No capacity wake is provided.
    assert!(a.remote_info(b.id()).await.is_some());
    tokio::time::timeout(Duration::from_millis(250), async {
        while !held
            .bootstrap_cancelled_paths
            .lock()
            .unwrap()
            .contains(&first_address)
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("a path omitted from the new dispatcher list ends its old wait");
    assert!(held.hold.load(Ordering::SeqCst));
    assert!(
        held.bootstrap_pending_paths
            .lock()
            .unwrap()
            .contains(&second_address)
    );
    assert!(
        !held
            .bootstrap_cancelled_paths
            .lock()
            .unwrap()
            .contains(&second_address)
    );
    assert!(
        owners.iter().any(|owner| owner.upgrade().is_some()),
        "the original Noq sender stays alive"
    );
    assert!(!attempt.is_finished());
    attempt.abort();
    let _ = attempt.await;
    tokio::join!(a.close(), b.close());
}

impl Drop for IndependentSender {
    fn drop(&mut self) {
        if self.cloned
            && let Some(held) = &self.held
        {
            held.active_clones.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

#[tokio::test]
async fn ready_custom_fallback_abandons_an_earlier_senders_pending_wait() {
    let first = LegacyCarrier::new();
    let fallback = LegacyCarrier::new();
    let right = LegacyCarrier::new();
    let held = Arc::new(HeldBootstrap::default());
    held.hold.store(true, Ordering::SeqCst);
    let builder = || {
        Endpoint::builder(presets::Minimal)
            .portmapper_config(PortmapperConfig::Disabled)
            .clear_ip_transports()
            .clear_relay_transports()
    };
    let a = builder()
        .add_custom_transport(Arc::new(IndependentCarrier {
            carrier: first,
            calls: Arc::new(CloneCalls::default()),
            held: Some(held.clone()),
        }))
        .add_custom_transport(fallback)
        .bind()
        .await
        .unwrap();
    let b = builder()
        .alpns(vec![ALPN.to_vec()])
        .add_custom_transport(right.clone())
        .bind()
        .await
        .unwrap();
    let target =
        EndpointAddr::new(b.id()).with_addrs([TransportAddr::Custom(custom(right.address))]);
    let (client, server) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(a.connect(target, ALPN), async {
            b.accept().await.unwrap().await
        })
    })
    .await
    .unwrap();
    let (client, server) = (client.unwrap(), server.unwrap());
    let ids = (client.stable_id(), server.stable_id());
    let mut send = client.open_uni().await.unwrap();
    send.write_all(b"fallback retains a real stream")
        .await
        .unwrap();
    send.finish().unwrap();
    let mut recv = server.accept_uni().await.unwrap();
    assert_eq!(
        recv.read_to_end(64).await.unwrap(),
        b"fallback retains a real stream"
    );
    assert!(held.pending.load(Ordering::SeqCst) > 0);
    assert!(
        held.cancelled.load(Ordering::SeqCst) > 0,
        "a later Ready sender abandons the earlier sender's binding wait through ResourceBound"
    );
    assert_eq!((client.stable_id(), server.stable_id()), ids);
    tokio::join!(a.close(), b.close());
}

#[tokio::test]
async fn invalid_custom_sender_and_resource_denial_release_only_abandoned_waits_on_a_live_stream() {
    let first = Arc::new(HeldBootstrap::default());
    let second = Arc::new(HeldBootstrap::default());
    first.hold.store(true, Ordering::SeqCst);
    second.hold.store(true, Ordering::SeqCst);
    let allowed = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let current = allowed.clone();
    let builder = || {
        Endpoint::builder(presets::Minimal)
            .portmapper_config(PortmapperConfig::Disabled)
            .clear_relay_transports()
            .bind_addr((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
    };
    let a = builder()
        .relay_resource_policy(
            iroh::endpoint::RelayResourcePolicy::default()
                .with_custom_addresses(move |_| current.load(Ordering::SeqCst)),
        )
        .add_custom_transport(Arc::new(IndependentCarrier {
            carrier: LegacyCarrier::new(),
            calls: Arc::new(CloneCalls::default()),
            held: Some(first.clone()),
        }))
        .add_custom_transport(Arc::new(IndependentCarrier {
            carrier: LegacyCarrier::new(),
            calls: Arc::new(CloneCalls::default()),
            held: Some(second.clone()),
        }))
        .bind()
        .await
        .unwrap();
    let right = LegacyCarrier::new();
    let b = builder()
        .alpns(vec![ALPN.to_vec()])
        .add_custom_transport(right.clone())
        .bind()
        .await
        .unwrap();
    let target = EndpointAddr::new(b.id()).with_addrs(
        b.addr()
            .addrs
            .into_iter()
            .filter(|addr| matches!(addr, TransportAddr::Ip(_))),
    );
    let (client, server) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(a.connect(target, ALPN), async {
            b.accept().await.unwrap().await
        })
    })
    .await
    .unwrap();
    let (client, server) = (client.unwrap(), server.unwrap());
    let ids = (client.stable_id(), server.stable_id());
    let mut send = client.open_uni().await.unwrap();
    let stream = send.id();
    send.write_all(b"before").await.unwrap();
    let mut recv = server.accept_uni().await.unwrap();
    let mut before = [0; 6];
    recv.read_exact(&mut before).await.unwrap();
    assert_eq!(&before, b"before");
    a.open_data_transport_path(&client, TransportAddr::Custom(custom(right.address)))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while first.pending.load(Ordering::SeqCst) == 0
            || second.pending.load(Ordering::SeqCst) == 0
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("both actual custom senders are Pending beside the healthy original IP stream");
    first.invalid.store(true, Ordering::SeqCst);
    first.wake.wake();
    tokio::time::timeout(Duration::from_millis(250), async {
        while first.cancelled.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("an invalid earlier sender is cleaned even while the later sender remains Pending");
    assert_eq!(second.cancelled.load(Ordering::SeqCst), 0);
    let second_pending = second.pending.load(Ordering::SeqCst);
    *second.deny_resource_on_valid.lock().unwrap() = Some(allowed.clone());
    second.wake.wake();
    tokio::time::timeout(Duration::from_millis(250), async {
        while second.cancelled.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("policy rejection before inner repoll releases the old wait");
    assert!(!allowed.load(Ordering::SeqCst));
    assert_eq!(
        second.pending.load(Ordering::SeqCst),
        second_pending,
        "resource rejection happened before another inner poll"
    );
    send.write_all(b"after").await.unwrap();
    let mut after = [0; 5];
    tokio::time::timeout(Duration::from_secs(1), recv.read_exact(&mut after))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&after, b"after");
    assert_eq!(send.id(), stream);
    assert_eq!((client.stable_id(), server.stable_id()), ids);
    assert!(
        client
            .paths()
            .iter()
            .any(|path| path.is_selected() && matches!(path.remote_addr(), TransportAddr::Ip(_)))
    );
    tokio::join!(a.close(), b.close());
}

#[tokio::test]
async fn real_bootstrap_clones_cross_the_resource_wrapper_and_leave_the_original_stream_usable() {
    let left = LegacyCarrier::new();
    let right = LegacyCarrier::new();
    let left_calls = Arc::new(CloneCalls::default());
    let right_calls = Arc::new(CloneCalls::default());
    let allowed = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let current = allowed.clone();
    let builder = || {
        Endpoint::builder(presets::Minimal)
            .portmapper_config(PortmapperConfig::Disabled)
            .clear_ip_transports()
            .clear_relay_transports()
    };
    let a = builder()
        .relay_resource_policy(
            iroh::endpoint::RelayResourcePolicy::default()
                .with_custom_addresses(move |_| current.load(Ordering::SeqCst)),
        )
        .add_custom_transport(Arc::new(IndependentCarrier {
            carrier: left,
            calls: left_calls.clone(),
            held: None,
        }))
        .bind()
        .await
        .unwrap();
    let b = builder()
        .alpns(vec![ALPN.to_vec()])
        .add_custom_transport(Arc::new(IndependentCarrier {
            carrier: right.clone(),
            calls: right_calls.clone(),
            held: None,
        }))
        .bind()
        .await
        .unwrap();
    let target =
        EndpointAddr::new(b.id()).with_addrs([TransportAddr::Custom(custom(right.address))]);
    let (client, server) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(a.connect(target, ALPN), async {
            b.accept().await.unwrap().await
        })
    })
    .await
    .unwrap();
    let client = client.unwrap();
    let server = server.unwrap();
    let original = (client.stable_id(), server.stable_id());
    let (mut send, _) = client.open_bi().await.unwrap();
    send.write_all(b"before").await.unwrap();
    let (_, mut recv) = server.accept_bi().await.unwrap();
    let mut before = [0; 6];
    recv.read_exact(&mut before).await.unwrap();
    assert_eq!(&before, b"before");
    assert!(
        left_calls.independent.load(Ordering::SeqCst) > 0,
        "ResourceBoundSender forwards the clone contract"
    );
    assert!(
        left_calls.independent_sends.load(Ordering::SeqCst) > 0,
        "Mixed bootstrap uses the independent handle"
    );
    assert!(
        left_calls.original_sends.load(Ordering::SeqCst) > 0,
        "the connection driver retains its original handle"
    );
    allowed.store(false, Ordering::SeqCst);
    send.write_all(b"after").await.unwrap();
    let mut after = [0; 5];
    assert!(
        tokio::time::timeout(Duration::from_millis(150), recv.read_exact(&mut after))
            .await
            .is_err(),
        "the dynamic wrapper policy still blocks the original custom path"
    );
    allowed.store(true, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(3), recv.read_exact(&mut after))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&after, b"after");
    assert_eq!((client.stable_id(), server.stable_id()), original);
    client.close(0u32.into(), b"owned consumer ended");
    server.close(0u32.into(), b"owned consumer ended");
    tokio::join!(a.close(), b.close());
}

#[tokio::test]
async fn cancelling_a_pending_first_flight_drops_its_waiting_clone_without_capacity_recovery() {
    let left = LegacyCarrier::new();
    let right = LegacyCarrier::new();
    let held = Arc::new(HeldBootstrap::default());
    held.hold.store(true, Ordering::SeqCst);
    let builder = || {
        Endpoint::builder(presets::Minimal)
            .portmapper_config(PortmapperConfig::Disabled)
            .clear_ip_transports()
            .clear_relay_transports()
    };
    let a = builder()
        .add_custom_transport(Arc::new(IndependentCarrier {
            carrier: left,
            calls: Arc::new(CloneCalls::default()),
            held: Some(held.clone()),
        }))
        .bind()
        .await
        .unwrap();
    let b = builder()
        .alpns(vec![ALPN.to_vec()])
        .add_custom_transport(right.clone())
        .bind()
        .await
        .unwrap();
    let target =
        EndpointAddr::new(b.id()).with_addrs([TransportAddr::Custom(custom(right.address))]);
    let dialing = a.clone();
    let attempt = tokio::spawn(async move { dialing.connect(target, ALPN).await });
    tokio::time::timeout(Duration::from_secs(2), async {
        while held.pending.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the actual first flight must reach a pending custom carrier");
    assert!(held.active_clones.load(Ordering::SeqCst) > 0);
    attempt.abort();
    assert!(attempt.await.unwrap_err().is_cancelled());
    let owner_destroyed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if held
                .owners
                .lock()
                .unwrap()
                .iter()
                .all(|owner| owner.upgrade().is_none())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok();
    let retired = tokio::time::timeout(Duration::from_secs(2), async {
        while held.active_clones.load(Ordering::SeqCst) != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok();
    // Always restore the owned carrier before cleanup, including the red case.
    held.hold.store(false, Ordering::SeqCst);
    held.wake.wake();
    tokio::join!(a.close(), b.close());
    println!(
        "{}",
        serde_json::json!({"event":"pending_first_flight_cancellation", "caller_cancelled":true,
        "original_sender_destroyed_before_endpoint_close":owner_destroyed,
        "clones_retired_while_capacity_full":retired,"pending_polls":held.pending.load(Ordering::SeqCst)})
    );
    assert!(
        owner_destroyed,
        "the cancelled test connection must release its original sender before judging clone retirement"
    );
    assert!(
        retired,
        "cancelled first-flight work must not retain its polling handle until capacity returns"
    );
}

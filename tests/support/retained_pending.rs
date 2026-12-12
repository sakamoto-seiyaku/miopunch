//! A live Noq driver abandons one full carrier binding while its stream survives.
use std::{
    collections::{HashMap, HashSet},
    io::{self, IoSliceMut},
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use noq::{AsyncUdpSocket, FourTuple, Runtime, UdpSender};
use tokio::sync::mpsc;
use tokio_util::sync::PollSender;

#[derive(Debug)]
struct FullQueue {
    blocked: [SocketAddr; 2],
    outbound: mpsc::Sender<(SocketAddr, Vec<u8>)>,
    received: Mutex<mpsc::Receiver<(SocketAddr, Vec<u8>)>>,
    pending: Mutex<HashSet<FourTuple>>,
    cancelled: Mutex<Vec<FourTuple>>,
    committed: Mutex<HashMap<SocketAddr, usize>>,
    owner: Mutex<Option<Weak<()>>>,
}

#[derive(Debug)]
struct QueueSocket {
    inner: Box<dyn AsyncUdpSocket>,
    queue: Arc<FullQueue>,
}

#[derive(Debug)]
struct QueueSender {
    inner: Pin<Box<dyn UdpSender>>,
    queue: Arc<FullQueue>,
    waiting: HashMap<FourTuple, PollSender<(SocketAddr, Vec<u8>)>>,
    owner: Arc<()>,
}

impl AsyncUdpSocket for QueueSocket {
    fn create_sender(&self) -> Pin<Box<dyn UdpSender>> {
        Box::pin(QueueSender {
            inner: self.inner.create_sender(),
            queue: self.queue.clone(),
            waiting: HashMap::new(),
            owner: Arc::new(()),
        })
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        metas: &mut [noq::udp::RecvMeta],
    ) -> Poll<io::Result<usize>> {
        self.inner.poll_recv(cx, bufs, metas)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

impl UdpSender for QueueSender {
    fn poll_send(
        mut self: Pin<&mut Self>,
        transmit: &noq::udp::Transmit<'_>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.queue.blocked.contains(&transmit.destination) {
            return self.inner.as_mut().poll_send(transmit, cx);
        }
        let this = &mut *self;
        let path = FourTuple::new(transmit.destination, transmit.src_ip);
        {
            let mut owner = this.queue.owner.lock().unwrap();
            if let Some(owner) = owner.as_ref() {
                assert!(
                    owner.ptr_eq(&Arc::downgrade(&this.owner)),
                    "both pending bindings use the retained connection driver"
                );
            } else {
                *owner = Some(Arc::downgrade(&this.owner));
            }
        }
        let sender = this
            .waiting
            .entry(path)
            .or_insert_with(|| PollSender::new(this.queue.outbound.clone()));
        if sender.poll_reserve(cx).is_pending() {
            this.queue.pending.lock().unwrap().insert(path);
            return Poll::Pending;
        }
        sender
            .send_item((transmit.destination, transmit.contents.to_vec()))
            .unwrap();
        this.queue.pending.lock().unwrap().remove(&path);
        *this
            .queue
            .committed
            .lock()
            .unwrap()
            .entry(transmit.destination)
            .or_default() += 1;
        Poll::Ready(Ok(()))
    }

    fn cancel_pending(mut self: Pin<&mut Self>, path: FourTuple) {
        self.waiting.remove(&path);
        self.queue.pending.lock().unwrap().remove(&path);
        self.queue.cancelled.lock().unwrap().push(path);
    }
}

#[tokio::test]
async fn restriction_installation_releases_only_the_abandoned_binding_in_a_live_driver() {
    retained_driver(false).await;
}

#[tokio::test]
async fn dynamic_permission_releases_only_the_abandoned_binding_in_a_live_driver() {
    retained_driver(true).await;
}

async fn open_candidate(client: &noq::Connection, remote: SocketAddr) -> noq::OpenPath {
    loop {
        // Reading "before" on the server doesn't order receipt of its path CIDs.
        // Snapshot before opening so we can't miss a concurrent CID arrival.
        let received = client.stats().frame_rx.path_new_connection_id;
        let opening = client.open_path(remote, noq::PathStatus::Backup);
        if opening.path_id().is_some() {
            // The driver sends the challenge. Validation cannot finish on a full carrier.
            return opening;
        }
        assert_eq!(
            opening.await.unwrap_err(),
            noq::PathError::RemoteCidsExhausted,
            "unexpected rejection opening {remote}"
        );
        while client.stats().frame_rx.path_new_connection_id == received {
            tokio::task::yield_now().await;
        }
    }
}

async fn retained_driver(dynamic: bool) {
    use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let der = CertificateDer::from(cert.cert);
    let key = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
    let mut transport = noq::TransportConfig::default();
    transport.max_concurrent_multipath_paths(4);
    let transport = Arc::new(transport);
    let mut server_config =
        noq::ServerConfig::with_single_cert(vec![der.clone()], key.into()).unwrap();
    server_config.transport_config(transport.clone());
    let server_endpoint =
        noq::Endpoint::server(server_config, "127.0.0.1:0".parse().unwrap()).unwrap();
    let remote = server_endpoint.local_addr().unwrap();
    let unused = [
        std::net::UdpSocket::bind("127.0.0.1:0").unwrap(),
        std::net::UdpSocket::bind("127.0.0.1:0").unwrap(),
    ];
    let blocked = unused.each_ref().map(|socket| socket.local_addr().unwrap());
    assert_ne!(blocked[0], blocked[1]);
    let (outbound, received) = mpsc::channel(1);
    outbound
        .try_send((remote, b"queue remains Full".to_vec()))
        .unwrap();
    let queue = Arc::new(FullQueue {
        blocked,
        outbound,
        received: Mutex::new(received),
        pending: Mutex::new(HashSet::new()),
        cancelled: Mutex::new(Vec::new()),
        committed: Mutex::new(HashMap::new()),
        owner: Mutex::new(None),
    });
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_nonblocking(true).unwrap();
    let mut endpoint = noq::Endpoint::new_with_abstract_socket(
        Default::default(),
        None,
        Box::new(QueueSocket {
            inner: noq::TokioRuntime.wrap_udp_socket(socket).unwrap(),
            queue: queue.clone(),
        }),
        Arc::new(noq::TokioRuntime),
    )
    .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(der).unwrap();
    let mut client_config = noq::ClientConfig::with_root_certificates(Arc::new(roots)).unwrap();
    client_config.transport_config(transport);
    endpoint.set_default_client_config(client_config);
    let (client, server) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(endpoint.connect(remote, "localhost").unwrap(), async {
            server_endpoint.accept().await.unwrap().await
        })
    })
    .await
    .unwrap();
    let (client, server) = (client.unwrap(), server.unwrap());
    let ids = (client.stable_id(), server.stable_id());
    let (mut send, _) = client.open_bi().await.unwrap();
    send.write_all(b"before").await.unwrap();
    let (_, mut recv) = server.accept_bi().await.unwrap();
    let stream = send.id();
    let mut before = [0; 6];
    recv.read_exact(&mut before).await.unwrap();
    assert_eq!(&before, b"before");
    let allowed = Arc::new(AtomicBool::new(true));
    if dynamic {
        let allowed = allowed.clone();
        client.restrict_network_paths(move |path| {
            path.remote() != blocked[0] || allowed.load(Ordering::Acquire)
        });
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    let (pending_a, pending_b) = tokio::time::timeout_at(deadline, async {
        let a = open_candidate(&client, blocked[0]).await;
        let b = open_candidate(&client, blocked[1]).await;
        (a, b)
    })
    .await
    .expect("peer provides connection IDs for both backup paths");
    tokio::time::timeout_at(deadline, async {
        while queue.pending.lock().unwrap().len() != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both real QUIC candidate batches wait on the full carrier");
    {
        let pending = queue.pending.lock().unwrap();
        for remote in blocked {
            assert!(pending.iter().any(|path| path.remote() == remote));
        }
    }
    let original_owner = queue.owner.lock().unwrap().as_ref().unwrap().clone();
    if dynamic {
        allowed.store(false, Ordering::Release);
        client.path(noq::PathId::ZERO).unwrap().ping().unwrap();
    } else {
        client.restrict_network_paths(move |path| path.remote() != blocked[0]);
    }
    tokio::time::timeout(Duration::from_millis(250), async {
        while queue.cancelled.lock().unwrap().iter().all(|path| path.remote() != blocked[0]) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }).await.expect("retiring one batch releases its capacity wait without dropping the driver or restoring capacity");
    assert!(
        original_owner.upgrade().is_some(),
        "the original Noq sender remains alive"
    );
    assert!(
        queue
            .pending
            .lock()
            .unwrap()
            .iter()
            .any(|path| path.remote() == blocked[1]),
        "the sibling binding keeps its own readiness wait"
    );
    assert_eq!(
        queue.received.lock().unwrap().try_recv().unwrap().1,
        b"queue remains Full"
    );
    tokio::time::timeout(Duration::from_millis(250), async {
        while !queue.committed.lock().unwrap().contains_key(&blocked[1]) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("recovered capacity belongs to the still-permitted binding");
    let delivered = queue.received.lock().unwrap().try_recv().unwrap();
    assert_eq!(delivered.0, blocked[1]);
    assert!(
        !delivered.1.is_empty(),
        "the queued candidate is actual encoded QUIC"
    );
    assert!(!queue.committed.lock().unwrap().contains_key(&blocked[0]));
    send.write_all(b"after").await.unwrap();
    let mut after = [0; 5];
    tokio::time::timeout(Duration::from_secs(1), recv.read_exact(&mut after))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&after, b"after");
    assert_eq!(send.id(), stream);
    assert_eq!((client.stable_id(), server.stable_id()), ids);
    assert!(original_owner.upgrade().is_some());
    println!(
        "RETAINED_PENDING dynamic={dynamic} original_sender_alive=true original_stream=true sibling_committed=true abandoned_committed=false"
    );
    drop((pending_a, pending_b));
    client.close(0u32.into(), b"fixture complete");
    server.close(0u32.into(), b"fixture complete");
    endpoint.wait_idle().await;
    server_endpoint.wait_idle().await;
}

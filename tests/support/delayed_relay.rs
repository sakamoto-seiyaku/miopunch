use std::{
    net::{Ipv4Addr, SocketAddr},
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Notify,
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

// Delay each relay TCP leg independently, leaving the relay protocol and
// encrypted QUIC packets intact. The reader keeps collecting bytes during delay.
pub async fn delay_relay(
    target: std::net::SocketAddr,
    delay: Duration,
) -> (iroh::RelayUrl, tokio_util::sync::CancellationToken) {
    delay_relay_with_rate(target, delay, None).await
}

pub async fn delay_relay_with_rate(
    target: std::net::SocketAddr,
    delay: Duration,
    downstream_bytes_per_second: Option<NonZeroUsize>,
) -> (iroh::RelayUrl, tokio_util::sync::CancellationToken) {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let stop = tokio_util::sync::CancellationToken::new();
    let cancelled = stop.clone();
    tokio::spawn(async move {
        let mut circuits = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                _ = cancelled.cancelled() => break,
                accepted = listener.accept() => {
                    let (peer, _) = accepted.unwrap();
                    circuits.spawn(async move {
                        let relay = tokio::net::TcpStream::connect(target).await?;
                        peer.set_nodelay(true)?;
                        relay.set_nodelay(true)?;
                        let (peer_read, peer_write) = peer.into_split();
                        let (relay_read, relay_write) = relay.into_split();
                        tokio::select! {
                            result = delay_relay_leg(peer_read, relay_write, delay, None) => result,
                            result = delay_relay_leg(relay_read, peer_write, delay, downstream_bytes_per_second) => result,
                        }
                    });
                }
                _ = circuits.join_next(), if !circuits.is_empty() => {}
            }
        }
    });
    (format!("http://{address}").parse().unwrap(), stop)
}

async fn delay_relay_leg(
    mut read: tokio::net::tcp::OwnedReadHalf,
    mut write: tokio::net::tcp::OwnedWriteHalf,
    delay: Duration,
    bytes_per_second: Option<NonZeroUsize>,
) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (send, mut receive) = tokio::sync::mpsc::channel::<(tokio::time::Instant, Vec<u8>)>(128);
    let reader = async {
        let mut buffer = [0; 4096];
        loop {
            let len = read.read(&mut buffer).await?;
            if len == 0
                || send
                    .send((tokio::time::Instant::now() + delay, buffer[..len].to_vec()))
                    .await
                    .is_err()
            {
                return Ok(());
            }
        }
    };
    let writer = async {
        let mut next_send = None;
        while let Some((ready, bytes)) = receive.recv().await {
            tokio::time::sleep_until(next_send.map_or(ready, |next| ready.max(next))).await;
            write.write_all(&bytes).await?;
            if let Some(rate) = bytes_per_second {
                let spacing = Duration::from_secs_f64(bytes.len() as f64 / rate.get() as f64);
                next_send = Some(tokio::time::Instant::now() + spacing);
            }
        }
        Ok(())
    };
    tokio::select! {
        result = reader => result,
        result = writer => result,
    }
}

pub struct RelayGate {
    pub address: SocketAddr,
    hold: Arc<AtomicBool>,
    wake: Arc<Notify>,
    active: Arc<AtomicUsize>,
    stop: CancellationToken,
    task: JoinHandle<()>,
}
impl RelayGate {
    pub async fn new(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let hold = Arc::new(AtomicBool::new(false));
        let wake = Arc::new(Notify::new());
        let active = Arc::new(AtomicUsize::new(0));
        let stop = CancellationToken::new();
        let hold_task = hold.clone();
        let wake_task = wake.clone();
        let active_task = active.clone();
        let stop_task = stop.clone();
        let task = tokio::spawn(async move {
            let mut sessions = JoinSet::new();
            loop {
                tokio::select! {
                    _ = stop_task.cancelled() => break,
                    connection = listener.accept() => {
                        let (mut incoming, _) = connection.unwrap(); let held = hold_task.load(Ordering::SeqCst); let wake = wake_task.clone(); let hold = hold_task.clone(); let stop = stop_task.clone(); let active = active_task.clone(); active.fetch_add(1, Ordering::SeqCst);
                        sessions.spawn(async move { let _active = ActiveRelaySession(active); if held { loop { let notified = wake.notified(); tokio::pin!(notified); notified.as_mut().enable(); if !hold.load(Ordering::SeqCst) { break; } tokio::select! { _ = stop.cancelled() => return, _ = notified => {} } } }
                            let work = async { let mut outgoing = TcpStream::connect(upstream).await?; tokio::io::copy_bidirectional(&mut incoming, &mut outgoing).await.map(|_| ()) };
                            tokio::select! { _ = stop.cancelled() => {}, _ = work => {} }
                        });
                    },
                    Some(result) = sessions.join_next() => { result.unwrap(); },
                }
            }
            while let Some(result) = sessions.join_next().await {
                result.unwrap();
            }
        });
        Self {
            address,
            hold,
            wake,
            active,
            stop,
            task,
        }
    }
    pub fn hold_new(&self) {
        self.hold.store(true, Ordering::SeqCst);
    }
    pub fn release(&self) {
        self.hold.store(false, Ordering::SeqCst);
        self.wake.notify_waiters();
    }
    pub fn active(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }
    pub async fn close(self) {
        self.stop.cancel();
        self.task.await.unwrap();
    }
}
struct ActiveRelaySession(Arc<AtomicUsize>);

impl Drop for ActiveRelaySession {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

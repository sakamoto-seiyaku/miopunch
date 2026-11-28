//! An owned wire fault boundary; Ergo and the real IRC/QUIC adapters handle protocol.
use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::Notify,
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

pub struct Proxy {
    pub address: SocketAddr,
    frames: Arc<AtomicUsize>,
    held: Arc<AtomicBool>,
    held_at: Arc<AtomicU64>,
    released_at: AtomicU64,
    release: Arc<Notify>,
    stop: CancellationToken,
    task: Option<JoinHandle<()>>,
}

impl Proxy {
    pub async fn new(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let frames = Arc::new(AtomicUsize::new(0));
        let held = Arc::new(AtomicBool::new(false));
        let held_at = Arc::new(AtomicU64::new(0));
        let observed_hold = held_at.clone();
        let release = Arc::new(Notify::new());
        let stop = CancellationToken::new();
        let (count, hold, wake, done) =
            (frames.clone(), held.clone(), release.clone(), stop.clone());
        let task = tokio::spawn(async move {
            let mut sessions = JoinSet::new();
            loop {
                tokio::select! {
                    _ = done.cancelled() => break,
                    incoming = listener.accept() => {
                        let (incoming, _) = incoming.unwrap();
                        let (count, hold, wake, done) = (count.clone(), hold.clone(), wake.clone(), done.clone());
                        let observed_hold = observed_hold.clone();
                        sessions.spawn(async move {
                            let work = async {
                                let outgoing = TcpStream::connect(upstream).await?;
                                let (reader, mut writer) = incoming.into_split();
                                let (mut replies, mut requests) = outgoing.into_split();
                                let forward = async {
                                    let mut reader = BufReader::new(reader);
                                    let mut line = Vec::new();
                                    loop {
                                        line.clear();
                                        if reader.read_until(b'\n', &mut line).await? == 0 { break; }
                                        if line.starts_with(b"PRIVMSG ") {
                                            if hold.load(Ordering::SeqCst) {
                                                let _ = observed_hold.compare_exchange(0, now_ms(), Ordering::SeqCst, Ordering::SeqCst);
                                            }
                                            count.fetch_add(1, Ordering::SeqCst);
                                            loop {
                                                let notified = wake.notified();
                                                tokio::pin!(notified);
                                                notified.as_mut().enable();
                                                if !hold.load(Ordering::SeqCst) { break; }
                                                notified.await;
                                            }
                                        }
                                        requests.write_all(&line).await?;
                                    }
                                    Ok::<_, std::io::Error>(())
                                };
                                tokio::try_join!(forward, tokio::io::copy(&mut replies, &mut writer))?;
                                Ok::<_, std::io::Error>(())
                            };
                            tokio::select! { _ = done.cancelled() => {}, _ = work => {} }
                        });
                    },
                    Some(result) = sessions.join_next(), if !sessions.is_empty() => { result.unwrap(); },
                }
            }
            while let Some(result) = sessions.join_next().await {
                result.unwrap();
            }
        });
        Self {
            address,
            frames,
            held,
            held_at,
            released_at: AtomicU64::new(0),
            release,
            stop,
            task: Some(task),
        }
    }

    pub fn frames(&self) -> usize {
        self.frames.load(Ordering::SeqCst)
    }
    pub fn hold(&self) {
        self.held.store(true, Ordering::SeqCst);
    }
    pub fn release(&self) {
        self.released_at.store(now_ms(), Ordering::SeqCst);
        self.held.store(false, Ordering::SeqCst);
        self.release.notify_waiters();
    }
    pub fn hold_times_ms(&self) -> (u64, u64) {
        (
            self.held_at.load(Ordering::SeqCst),
            self.released_at.load(Ordering::SeqCst),
        )
    }
    pub async fn close(mut self) {
        self.stop.cancel();
        self.task.take().unwrap().await.unwrap();
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

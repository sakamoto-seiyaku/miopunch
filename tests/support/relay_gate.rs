use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Notify, watch},
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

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
        Self::with_downstream_gate(upstream, None).await
    }

    pub async fn with_downstream_gate(
        upstream: SocketAddr,
        downstream_gate: Option<watch::Receiver<bool>>,
    ) -> Self {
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
                        let (incoming, _) = connection.unwrap(); let held = hold_task.load(Ordering::SeqCst); let wake = wake_task.clone(); let hold = hold_task.clone(); let stop = stop_task.clone(); let active = active_task.clone(); active.fetch_add(1, Ordering::SeqCst);
                        let downstream_gate = downstream_gate.clone();
                        sessions.spawn(async move { let _active = ActiveRelaySession(active); if held { loop { let notified = wake.notified(); tokio::pin!(notified); notified.as_mut().enable(); if !hold.load(Ordering::SeqCst) { break; } tokio::select! { _ = stop.cancelled() => return, _ = notified => {} } } }
                            let work = relay_with_downstream_gate(incoming, upstream, downstream_gate);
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
async fn relay_with_downstream_gate(
    mut incoming: TcpStream,
    upstream: SocketAddr,
    mut gate: Option<watch::Receiver<bool>>,
) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut outgoing = TcpStream::connect(upstream).await?;
    let (mut client_read, mut client_write) = incoming.split();
    let (mut relay_read, mut relay_write) = outgoing.split();
    let upload = async {
        tokio::io::copy(&mut client_read, &mut relay_write).await?;
        relay_write.shutdown().await
    };
    let download = async {
        let mut buf = [0; 8192];
        loop {
            let n = relay_read.read(&mut buf).await?;
            if n == 0 {
                return client_write.shutdown().await;
            }
            if let Some(gate) = &mut gate {
                gate.wait_for(|hold| !hold)
                    .await
                    .map_err(|_| std::io::ErrorKind::BrokenPipe)?;
            }
            client_write.write_all(&buf[..n]).await?;
        }
    };
    tokio::try_join!(upload, download).map(|_| ())
}

struct ActiveRelaySession(Arc<AtomicUsize>);

impl Drop for ActiveRelaySession {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

//! Owned routed MQTT and cold-relay TCP gate for SDK timing regressions.
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Notify, mpsc},
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

type Routes = Arc<Mutex<BTreeMap<String, Vec<(usize, mpsc::Sender<Vec<u8>>)>>>>;

#[derive(Default)]
struct DatagramDelivery {
    muted: AtomicBool,
    publishes: AtomicUsize,
    initials: Mutex<BTreeSet<(String, Vec<u8>)>>,
}

fn initial_connection_ids(frame: &[u8]) -> Option<(&[u8], &[u8])> {
    let (_, packet) = miopunch_native_probe::mqtt_datagram::decode_datagram(frame).ok()?;
    if *packet.first()? & 0xf0 != 0xc0 || packet.get(1..5)? != [0, 0, 0, 1] {
        return None;
    }
    let suffix = packet.get(6..)?;
    let (destination, source) = suffix.split_at_checked(usize::from(*packet.get(5)?))?;
    let length = usize::from(*source.first()?);
    Some((destination, source.get(1..1 + length)?))
}
struct Active(Arc<AtomicUsize>);
impl Drop for Active {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
struct Subscriptions {
    id: usize,
    routes: Routes,
}
impl Drop for Subscriptions {
    fn drop(&mut self) {
        self.routes.lock().unwrap().retain(|_, subscribers| {
            subscribers.retain(|(id, _)| *id != self.id);
            !subscribers.is_empty()
        });
    }
}

async fn packet(socket: &mut (impl AsyncRead + Unpin)) -> io::Result<(u8, Vec<u8>)> {
    let kind = socket.read_u8().await?;
    let mut length = 0usize;
    let mut shift = 0;
    loop {
        let byte = socket.read_u8().await?;
        length += usize::from(byte & 127) << shift;
        if length > 8192 || shift > 21 {
            return Err(io::Error::other("owned MQTT packet limit"));
        }
        if byte & 128 == 0 {
            break;
        }
        shift += 7;
    }
    let mut body = vec![0; length];
    socket.read_exact(&mut body).await?;
    Ok((kind, body))
}
fn topic(body: &[u8]) -> io::Result<(String, usize)> {
    let length = body
        .get(..2)
        .map(|b| usize::from(u16::from_be_bytes(b.try_into().unwrap())))
        .ok_or_else(|| io::Error::other("owned topic length"))?;
    let bytes = body
        .get(2..2 + length)
        .ok_or_else(|| io::Error::other("owned topic body"))?;
    Ok((
        std::str::from_utf8(bytes)
            .map_err(io::Error::other)?
            .to_owned(),
        2 + length,
    ))
}
fn publish(topic: &str, bytes: &[u8]) -> Vec<u8> {
    let length = 2 + topic.len() + bytes.len();
    let mut frame = vec![0x30];
    let mut remaining = length;
    loop {
        let mut byte = (remaining % 128) as u8;
        remaining /= 128;
        if remaining != 0 {
            byte |= 128;
        }
        frame.push(byte);
        if remaining == 0 {
            break;
        }
    }
    frame.extend_from_slice(&(topic.len() as u16).to_be_bytes());
    frame.extend_from_slice(topic.as_bytes());
    frame.extend_from_slice(bytes);
    frame
}
async fn until_stopped(
    stop: &CancellationToken,
    session: impl std::future::Future<Output = io::Result<()>>,
) -> io::Result<()> {
    // All session I/O (including writes and channel sends) shares this lifetime.
    tokio::select! {
        biased;
        _ = stop.cancelled() => Ok(()),
        result = session => result,
    }
}

async fn serve(
    socket: TcpStream,
    id: usize,
    routes: Routes,
    delivery: Arc<DatagramDelivery>,
    stop: CancellationToken,
) -> io::Result<()> {
    let (mut reader, mut writer) = socket.into_split();
    let (decoded, mut packets) = mpsc::channel(64);
    // A publish to this connection must never cancel read_exact half-way
    // through another incoming MQTT frame. Only complete packets enter select.
    let mut readers = JoinSet::new();
    readers.spawn(async move {
        loop {
            let value = packet(&mut reader).await;
            let failed = value.is_err();
            if decoded.send(value).await.is_err() || failed {
                break;
            }
        }
    });
    let (outgoing, mut incoming) = mpsc::channel::<Vec<u8>>(64);
    let _subscriptions = Subscriptions {
        id,
        routes: routes.clone(),
    };
    let result = until_stopped(&stop, async {
        loop {
            let (kind, body) = tokio::select! {
                biased;
                frame = incoming.recv() => { writer.write_all(&frame.ok_or_else(|| io::Error::other("owned subscriber stopped"))?).await?; continue; },
                value = packets.recv() => value.ok_or_else(|| io::Error::other("owned packet reader stopped"))??,
            };
            match kind >> 4 {
                1 => writer.write_all(&[0x20, 2, 0, 0]).await?,
                8 => {
                    let identifier = body
                        .get(..2)
                        .ok_or_else(|| io::Error::other("owned subscribe ID"))?;
                    let (name, end) = topic(&body[2..])?;
                    if body.get(2 + end) != Some(&0) {
                        return Err(io::Error::other("owned fixture requires QoS0"));
                    }
                    routes
                        .lock()
                        .unwrap()
                        .entry(name)
                        .or_default()
                        .push((id, outgoing.clone()));
                    writer
                        .write_all(&[0x90, 3, identifier[0], identifier[1], 0])
                        .await?;
                }
                3 => {
                    if kind & 6 != 0 {
                        return Err(io::Error::other("owned publish QoS0 only"));
                    }
                    let (name, start) = topic(&body)?;
                    if body[start..].starts_with(b"MIO1") {
                        delivery.publishes.fetch_add(1, Ordering::SeqCst);
                        if let Some((destination, source)) = initial_connection_ids(&body[start..]) {
                            let mut initials = delivery.initials.lock().unwrap();
                            // A server Initial targets the earlier client's source ID.
                            // Retransmissions preserve the initiator's source ID.
                            if !initials.iter().any(|(_, earlier)| earlier == destination) {
                                initials.insert((name.clone(), source.to_vec()));
                            }
                        }
                        if delivery.muted.load(Ordering::SeqCst) {
                            continue;
                        }
                    }
                    let subscribers = routes
                        .lock()
                        .unwrap()
                        .get(&name)
                        .cloned()
                        .unwrap_or_default();
                    for (_, subscriber) in subscribers {
                        let _ = subscriber.send(publish(&name, &body[start..])).await;
                    }
                }
                10 => {
                    let identifier = body
                        .get(..2)
                        .ok_or_else(|| io::Error::other("owned unsubscribe ID"))?;
                    let (name, _) = topic(&body[2..])?;
                    if let Some(subscribers) = routes.lock().unwrap().get_mut(&name) {
                        subscribers.retain(|(owner, _)| *owner != id);
                    }
                    writer
                        .write_all(&[0xb0, 2, identifier[0], identifier[1]])
                        .await?;
                }
                12 => writer.write_all(&[0xd0, 0]).await?,
                14 => return Ok(()),
                _ => return Err(io::Error::other("unexpected owned MQTT packet")),
            }
        }
    })
    .await;
    readers.shutdown().await;
    result
}

pub struct Broker {
    pub address: SocketAddr,
    active: Arc<AtomicUsize>,
    routes: Routes,
    delivery: Arc<DatagramDelivery>,
    stop: CancellationToken,
    task: JoinHandle<()>,
}
impl Broker {
    pub async fn new() -> Self {
        Self::bind("127.0.0.1:0".parse().unwrap()).await
    }

    pub async fn bind(bind: SocketAddr) -> Self {
        let listener = TcpListener::bind(bind).await.unwrap();
        let address = listener.local_addr().unwrap();
        let active = Arc::new(AtomicUsize::new(0));
        let delivery = Arc::new(DatagramDelivery::default());
        let stop = CancellationToken::new();
        let active_task = active.clone();
        let routes = Routes::default();
        let task_routes = routes.clone();
        let datagrams = delivery.clone();
        let stop_task = stop.clone();
        let task = tokio::spawn(async move {
            let mut sessions = JoinSet::new();
            let mut id = 0;
            loop {
                tokio::select! {
                    _ = stop_task.cancelled() => break,
                    connection = listener.accept() => {
                        let (socket, _) = connection.unwrap();
                        id += 1;
                        let id = id;
                        let routes = task_routes.clone();
                        let stop = stop_task.clone();
                        let active = active_task.clone();
                        let datagrams = datagrams.clone();
                        active.fetch_add(1, Ordering::SeqCst);
                        sessions.spawn(async move {
                            let _active = Active(active);
                            let _ = serve(socket, id, routes, datagrams, stop).await;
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
            active,
            routes,
            delivery,
            stop,
            task,
        }
    }
    pub fn active(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }
    pub fn datagram_publishes(&self) -> usize {
        self.delivery.publishes.load(Ordering::SeqCst)
    }
    #[allow(dead_code)]
    pub fn datagram_routes(&self) -> Vec<String> {
        self.routes
            .lock()
            .unwrap()
            .keys()
            .filter_map(|topic| {
                topic
                    .strip_prefix("miopunch/test/")?
                    .strip_suffix("/packet")
                    .map(str::to_owned)
            })
            .collect()
    }
    #[allow(dead_code)]
    pub fn initial_dials_to(&self, route: &iroh_base::CustomAddr) -> usize {
        let bytes = route.data();
        let route: [u8; 16] = bytes[bytes.len() - 16..].try_into().unwrap();
        let topic = miopunch_native_probe::mqtt_datagram::topic(route);
        self.delivery
            .initials
            .lock()
            .unwrap()
            .iter()
            .filter(|(target, _)| target == &topic)
            .count()
    }
    pub fn mute_datagrams(&self) {
        self.delivery.muted.store(true, Ordering::SeqCst);
    }
    pub fn unmute_datagrams(&self) {
        self.delivery.muted.store(false, Ordering::SeqCst);
    }
    pub fn disconnect(&self) {
        self.stop.cancel();
    }
    pub async fn close(self) {
        self.disconnect();
        self.task.await.unwrap();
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
                        sessions.spawn(async move { let _active = Active(active); if held { loop { let notified = wake.notified(); tokio::pin!(notified); notified.as_mut().enable(); if !hold.load(Ordering::SeqCst) { break; } tokio::select! { _ = stop.cancelled() => return, _ = notified => {} } } }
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
pub async fn retired(broker: &Broker, gate: &RelayGate) -> (bool, u128, bool) {
    let immediate = broker.active() == 0 && gate.active() == 0;
    let started = tokio::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(1), async {
        while broker.active() != 0 || gate.active() != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let settled = started.elapsed().as_millis();
    tokio::time::sleep(Duration::from_millis(100)).await;
    (
        immediate,
        settled,
        broker.active() == 0 && gate.active() == 0,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_releases_a_session_with_backpressured_io() {
        let (sender, _receiver) = mpsc::channel(1);
        sender.try_send(vec![1]).unwrap();
        let stop = CancellationToken::new();
        let cancel = stop.clone();
        let (started, pending) = tokio::sync::oneshot::channel();
        let session = tokio::spawn(async move {
            until_stopped(&stop, async {
                let _ = started.send(());
                sender.send(vec![2]).await.map_err(io::Error::other)
            })
            .await
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            pending.await.unwrap();
            cancel.cancel();
            session.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn cancellation_releases_a_session_with_a_stalled_writer() {
        let (mut writer, _reader) = tokio::io::duplex(1);
        writer.write_all(&[1]).await.unwrap();
        let stop = CancellationToken::new();
        let (started, pending) = tokio::sync::oneshot::channel();
        let write = until_stopped(&stop, async {
            let _ = started.send(());
            writer.write_all(&[2]).await
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            let (result, ()) = tokio::join!(write, async {
                pending.await.unwrap();
                stop.cancel();
            });
            result.unwrap();
        })
        .await
        .unwrap();
    }
}

//! The MID1 consumer on a selected native or browser member session.
use crate::member_data_wire::{self as wire, Route};
use futures_util::{Stream, StreamExt, stream};
use iroh::{
    EndpointId,
    endpoint::{
        MemberConnection, MemberStream, WeakConnectionHandle,
        transports::{CustomEndpoint, CustomSender, CustomTransport, RecvInfo, Transmit},
    },
};
use iroh_base::CustomAddr;
use n0_future::time::timeout;
use n0_watcher::{Direct, Watchable};
use std::{
    collections::BTreeMap,
    io,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::{CancellationToken, PollSender};

pub const FIND: u8 = 0;
pub const ATTACH: u8 = 1;
pub const OFFER: u8 = 2;
pub const STREAM_SETUP: Duration = Duration::from_secs(5);

/// A buffered outer stream must give its ready egress/inner QUIC driver a turn
/// before filling the datagram queue in one poll. This is a work batch bound,
/// independent of time or traffic rate; genuinely full targets still drop.
#[derive(Default)]
pub struct ReceiveBatch(usize);

impl ReceiveBatch {
    pub async fn next(&mut self) {
        if self.0 < wire::QUEUE_DEPTH / 2 {
            self.0 += 1;
            return;
        }
        self.0 = 1;
        // Tokio defers this wake until ready tasks and its driver have run.
        // A direct self-wake can otherwise reclaim the native LIFO slot before
        // the egress task whose queue the previous batch just filled.
        #[cfg(not(target_arch = "wasm32"))]
        tokio::task::yield_now().await;
        // The browser executor schedules self-wakes at the back of its FIFO
        // microtask queue; it has no Tokio runtime/LIFO slot to defer through.
        #[cfg(target_arch = "wasm32")]
        {
            let mut yielded = false;
            std::future::poll_fn(|cx| {
                if std::mem::replace(&mut yielded, true) {
                    Poll::Ready(())
                } else {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
            })
            .await;
        }
    }
}

pub(crate) fn relay_address(via: EndpointId, route: Route) -> CustomAddr {
    CustomAddr::from_parts(
        wire::DATA_TRANSPORT_ID,
        &wire::address_data(via.as_bytes(), route),
    )
}

fn relay_via_bytes(address: &CustomAddr) -> Option<&[u8; 32]> {
    if address.id() != wire::DATA_TRANSPORT_ID || address.data().len() != 48 {
        return None;
    }
    address.data()[..32].try_into().ok()
}

pub fn relay_via(address: &CustomAddr) -> Option<EndpointId> {
    EndpointId::from_bytes(relay_via_bytes(address)?).ok()
}

fn has_member_relay(connection: &MemberConnection) -> bool {
    connection
        .connection()
        .has_open_custom_path(wire::DATA_TRANSPORT_ID)
}

pub fn eligible_outer(connection: &MemberConnection) -> bool {
    connection.close_reason().is_none()
        && !has_member_relay(connection)
        && connection
            .paths()
            .iter()
            .any(|path| path.is_selected() || path.stats().acknowledgment.is_some())
}

pub async fn read_operation(stream: &mut MemberStream) -> io::Result<u8> {
    let mut operation = [0];
    timeout(STREAM_SETUP, stream.streams().1.read_exact(&mut operation))
        .await
        .map_err(|_| io::ErrorKind::TimedOut)?
        .map_err(io::Error::other)?;
    Ok(operation[0])
}

#[derive(Clone, Debug)]
pub struct Outer {
    pub connection: MemberConnection,
    #[cfg(not(target_arch = "wasm32"))]
    pub register: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Debug)]
struct Packet {
    route: Route,
    bytes: Vec<u8>,
}

#[derive(Debug)]
struct Received {
    via: EndpointId,
    link: Arc<Link>,
    packet: Packet,
}

#[derive(Debug)]
struct Link {
    route: Route,
    original: WeakConnectionHandle,
    stopped: CancellationToken,
    outbound: mpsc::Sender<Packet>,
}

impl Link {
    fn live(&self) -> bool {
        !self.stopped.is_cancelled() && self.original.is_open()
    }
}

#[derive(Debug)]
struct State {
    enabled: Option<CancellationToken>,
    outers: BTreeMap<EndpointId, Outer>,
    links: BTreeMap<EndpointId, Arc<Link>>,
    incoming: Option<mpsc::Sender<Received>>,
}

#[derive(Debug)]
struct Shared {
    state: Mutex<State>,
    addresses: Watchable<Vec<CustomAddr>>,
    topology: watch::Sender<()>,
}

/// One endpoint transport whose registrations come and go with its outer sessions.
#[derive(Clone, Debug)]
pub struct MemberRelay(Arc<Shared>);

impl MemberRelay {
    pub fn new(enabled: bool) -> Self {
        Self(Arc::new(Shared {
            state: Mutex::new(State {
                enabled: enabled.then(CancellationToken::new),
                outers: BTreeMap::new(),
                links: BTreeMap::new(),
                incoming: None,
            }),
            addresses: Watchable::new(Vec::new()),
            topology: watch::Sender::new(()),
        }))
    }

    pub fn enabled(&self) -> bool {
        self.0.state.lock().unwrap().enabled.is_some()
    }

    pub fn set_enabled(&self, enabled: bool) {
        {
            let mut state = self.0.state.lock().unwrap();
            if enabled == state.enabled.is_some() {
                return;
            }
            if let Some(epoch) = state.enabled.take() {
                epoch.cancel();
            }
            state.links.clear();
            self.publish(&state);
            state.enabled = enabled.then(CancellationToken::new);
        }
        self.wake_topology();
    }

    fn wake_topology(&self) {
        self.0.topology.send_modify(|_| {});
    }

    pub fn track(&self, connection: &MemberConnection) -> OuterRegistration {
        let peer = connection.remote_id();
        let mut state = self.0.state.lock().unwrap();
        Self::retire_link(&mut state, peer);
        state.outers.insert(
            peer,
            Outer {
                connection: connection.clone(),
                #[cfg(not(target_arch = "wasm32"))]
                register: Default::default(),
            },
        );
        self.publish(&state);
        drop(state);
        self.wake_topology();
        OuterRegistration {
            relay: self.clone(),
            peer,
            stable: connection.stable_id(),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn outer(&self, peer: EndpointId) -> Option<Outer> {
        self.0.state.lock().unwrap().outers.get(&peer).cloned()
    }

    fn retire_link(state: &mut State, via: EndpointId) {
        if let Some(link) = state.links.remove(&via) {
            link.stopped.cancel();
        }
    }

    fn publish(&self, state: &State) {
        let _ = self.0.addresses.set(
            state
                .links
                .iter()
                .filter(|(_, link)| link.live())
                .map(|(via, link)| relay_address(*via, link.route))
                .collect(),
        );
    }

    fn link(&self, via: &[u8; 32]) -> Option<(EndpointId, Arc<Link>)> {
        // The current map only contains typed identities from admitted outer
        // sessions. Borrow the wire bytes to find that already validated key.
        self.0
            .state
            .lock()
            .unwrap()
            .links
            .get_key_value(via)
            .filter(|(_, link)| link.live())
            .map(|(&id, link)| (id, link.clone()))
    }

    pub fn permits_address(&self, address: &CustomAddr) -> bool {
        relay_via_bytes(address).is_some_and(|via| self.link(via).is_some())
    }

    /// Find a route through each current outer session within the caller's
    /// existing budget. Slow or full providers do not stall the other lanes.
    pub fn candidates(&self, peer: EndpointId) -> Option<impl Stream<Item = CustomAddr> + use<>> {
        let (epoch, mut outers) = {
            let state = self.0.state.lock().unwrap();
            let outers = state
                .outers
                .iter()
                .filter(|(via, _)| **via != peer)
                .map(|(_, outer)| outer.connection.clone())
                .collect::<Vec<_>>();
            (state.enabled.clone()?, outers)
        };
        outers.retain(eligible_outer);
        if outers.is_empty() {
            return None;
        }
        let relay = self.clone();
        let register = move |outer: MemberConnection| {
            let relay = relay.clone();
            let epoch = epoch.clone();
            async move {
                if !eligible_outer(&outer) {
                    return None;
                }
                let request = async {
                    let mut stream = outer.open_relay_bi().await?;
                    let (send, recv) = stream.streams();
                    send.write_all(&[FIND]).await?;
                    send.write_all(peer.as_bytes()).await?;
                    send.finish().map_err(io::Error::other)?;
                    let mut route = [0; 16];
                    recv.read_exact(&mut route)
                        .await
                        .map_err(io::Error::other)?;
                    let addr = relay_address(outer.remote_id(), route);
                    if !relay.permits_address(&addr) {
                        return Err(io::ErrorKind::NotConnected.into());
                    }
                    Ok::<_, io::Error>(addr)
                };
                tokio::select! {
                    biased;
                    _ = epoch.cancelled() => None,
                    result = timeout(STREAM_SETUP, request) => result.ok()?.ok(),
                }
            }
        };
        Some(
            stream::iter(outers)
                .map(register)
                .buffer_unordered(16)
                .filter_map(std::future::ready),
        )
    }

    /// Offer a setup result to the original QUIC dialer, which alone can
    /// open a path. The fallback stream itself carries no application bytes.
    async fn offer(&self, connection: &MemberConnection, address: &CustomAddr) -> io::Result<()> {
        let via = relay_via(address).ok_or(io::ErrorKind::InvalidData)?;
        let (_, link) = self
            .link(via.as_bytes())
            .ok_or(io::ErrorKind::NotConnected)?;
        let mut stream = connection.open_relay_bi().await?;
        let send = stream.streams().0;
        send.write_all(&[OFFER]).await?;
        send.write_all(relay_address(via, link.route).data())
            .await?;
        send.finish().map_err(io::Error::other)
    }

    pub async fn receive_offer(
        &self,
        connection: &MemberConnection,
        mut stream: MemberStream,
    ) -> io::Result<CustomAddr> {
        if !connection.side().is_client() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut bytes = [0; 48];
        timeout(STREAM_SETUP, stream.streams().1.read_exact(&mut bytes))
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?
            .map_err(io::Error::other)?;
        let address = CustomAddr::from_parts(wire::DATA_TRANSPORT_ID, &bytes);
        if !self.permits_address(&address) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        Ok(address)
    }

    /// Follow original path and topology changes. One attempt is bounded by
    /// the existing setup budget and carries no lease across attempts.
    pub async fn maintain<F: Future<Output = ()> + Send>(
        &self,
        connection: &MemberConnection,
        budget: Duration,
        needs_relay: impl Fn() -> bool,
        mut candidate: impl FnMut(CustomAddr) -> F,
    ) {
        let mut topology = self.0.topology.subscribe();
        let mut paths = connection.connection().path_events();
        loop {
            if self.link(connection.remote_id().as_bytes()).is_none()
                && !has_member_relay(connection)
                && needs_relay()
                && let Some(addresses) = self.candidates(connection.remote_id())
            {
                let attempt = async {
                    futures_util::pin_mut!(addresses);
                    while let Some(address) = addresses.next().await {
                        if !needs_relay() || has_member_relay(connection) {
                            break;
                        }
                        if connection.side().is_client() {
                            candidate(address).await;
                        } else if self.offer(connection, &address).await.is_ok() {
                            break;
                        }
                    }
                };
                let _ = timeout(budget, attempt).await;
            }
            tokio::select! {
                result = topology.changed() => { if result.is_err() { return; } }
                event = paths.next() => { if event.is_none() { return; } }
                _ = connection.closed() => return,
            }
        }
    }

    /// Attach on the same selected outer session. The provider may use the
    /// new token after it receives our ready byte.
    pub async fn attach(&self, outer: &MemberConnection, stream: MemberStream) -> io::Result<()> {
        let via = outer.remote_id();
        if !eligible_outer(outer) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let (epoch, incoming) = {
            let state = self.0.state.lock().unwrap();
            (
                state
                    .enabled
                    .clone()
                    .ok_or(io::ErrorKind::PermissionDenied)?,
                state.incoming.clone().ok_or(io::ErrorKind::NotConnected)?,
            )
        };
        let route = rand::random();
        let (mut send, mut recv, _) = stream.into_parts();
        let handshake = async {
            send.write_all(&wire::hello(route)).await?;
            let mut ack = [0; 4];
            recv.read_exact(&mut ack).await.map_err(io::Error::other)?;
            if &ack != wire::MAGIC {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok::<_, io::Error>(())
        };
        tokio::select! {
            biased;
            _ = epoch.cancelled() => return Err(io::ErrorKind::PermissionDenied.into()),
            result = timeout(STREAM_SETUP, handshake) => result.map_err(|_| io::ErrorKind::TimedOut)??,
        }
        let (outbound, mut sending) = mpsc::channel::<Packet>(wire::QUEUE_DEPTH);
        let link = Arc::new(Link {
            route,
            original: outer.connection().weak_handle(),
            stopped: epoch.child_token(),
            outbound,
        });
        {
            let mut state = self.0.state.lock().unwrap();
            if !link.live()
                || !state
                    .outers
                    .get(&via)
                    .is_some_and(|current| current.connection.stable_id() == outer.stable_id())
            {
                return Err(io::ErrorKind::NotConnected.into());
            }
            Self::retire_link(&mut state, via);
            state.links.insert(via, link.clone());
            self.publish(&state);
        }
        let registration = LinkRegistration {
            relay: self.clone(),
            via,
            link: link.clone(),
        };
        let outer = outer.clone();
        n0_future::task::spawn(async move {
            let _registration = registration;
            let invalid = async {
                let mut events = outer.connection().path_events();
                while eligible_outer(&outer) && events.next().await.is_some() {}
            };
            let transmit = async {
                timeout(STREAM_SETUP, send.write_all(&[1]))
                    .await
                    .map_err(|_| io::ErrorKind::TimedOut)??;
                while let Some(packet) = sending.recv().await {
                    if !link.live() {
                        return Err(io::ErrorKind::NotConnected.into());
                    }
                    wire::write_packet(&mut send, packet.route, packet.bytes).await?;
                }
                Ok::<_, io::Error>(())
            };
            let receive = async {
                let mut batch = ReceiveBatch::default();
                loop {
                    batch.next().await;
                    let mut header = [0; 18];
                    recv.read_exact(&mut header)
                        .await
                        .map_err(io::Error::other)?;
                    let (route, length) = wire::parse_header(&header)?;
                    let mut bytes = vec![0; length];
                    recv.read_exact(&mut bytes)
                        .await
                        .map_err(io::Error::other)?;
                    match incoming.try_send(Received {
                        via,
                        link: link.clone(),
                        packet: Packet { route, bytes },
                    }) {
                        Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                        Err(mpsc::error::TrySendError::Closed(_)) => return Ok::<_, io::Error>(()),
                    }
                }
            };
            tokio::select! {
                biased;
                _ = link.stopped.cancelled() => {},
                _ = outer.closed() => {},
                _ = invalid => {},
                _ = transmit => {},
                _ = receive => {},
            }
        });
        Ok(())
    }
}

pub struct OuterRegistration {
    relay: MemberRelay,
    peer: EndpointId,
    stable: usize,
}

impl Drop for OuterRegistration {
    fn drop(&mut self) {
        let mut state = self.relay.0.state.lock().unwrap();
        if state
            .outers
            .get(&self.peer)
            .is_some_and(|outer| outer.connection.stable_id() == self.stable)
        {
            state.outers.remove(&self.peer);
            MemberRelay::retire_link(&mut state, self.peer);
            self.relay.publish(&state);
            drop(state);
            self.relay.wake_topology();
        }
    }
}

struct LinkRegistration {
    relay: MemberRelay,
    via: EndpointId,
    link: Arc<Link>,
}

impl Drop for LinkRegistration {
    fn drop(&mut self) {
        self.link.stopped.cancel();
        let mut state = self.relay.0.state.lock().unwrap();
        if state
            .links
            .get(&self.via)
            .is_some_and(|other| Arc::ptr_eq(other, &self.link))
        {
            state.links.remove(&self.via);
            self.relay.publish(&state);
        }
    }
}

#[derive(Debug)]
struct RelayEndpoint {
    relay: MemberRelay,
    incoming: mpsc::Receiver<Received>,
}

impl CustomTransport for MemberRelay {
    fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
        let mut state = self.0.state.lock().unwrap();
        if state
            .incoming
            .as_ref()
            .is_some_and(|sender| !sender.is_closed())
        {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let (send, incoming) = mpsc::channel(wire::QUEUE_DEPTH);
        state.incoming = Some(send);
        Ok(Box::new(RelayEndpoint {
            relay: self.clone(),
            incoming,
        }))
    }
}

impl CustomEndpoint for RelayEndpoint {
    fn watch_local_addrs(&self) -> Direct<Vec<CustomAddr>> {
        self.relay.0.addresses.watch()
    }

    fn create_sender(&self) -> Arc<dyn CustomSender> {
        Arc::new(MemberSender::new(self.relay.clone()))
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        infos: &mut [RecvInfo],
    ) -> Poll<io::Result<usize>> {
        if bufs.is_empty() {
            return Poll::Ready(Ok(0));
        }
        loop {
            let Some(frame) = std::task::ready!(self.incoming.poll_recv(cx)) else {
                return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
            };
            if frame.link.live() && frame.packet.bytes.len() <= bufs[0].len() {
                let length = frame.packet.bytes.len();
                bufs[0][..length].copy_from_slice(&frame.packet.bytes);
                metas[0].len = length;
                metas[0].stride = length;
                infos[0] = RecvInfo::new(
                    relay_address(frame.via, frame.packet.route),
                    Some(relay_address(frame.via, frame.link.route)),
                );
                return Poll::Ready(Ok(1));
            }
        }
    }
}

#[derive(Debug)]
struct MemberSender {
    relay: MemberRelay,
    // Only pending bindings retain reservations. Retiring one remote/local
    // tuple cannot remove another tuple's wake, even on the same relay queue.
    sending: Mutex<BTreeMap<(CustomAddr, Option<CustomAddr>), (Arc<Link>, PollSender<Packet>)>>,
}

impl MemberSender {
    fn new(relay: MemberRelay) -> Self {
        Self {
            relay,
            sending: Mutex::new(BTreeMap::new()),
        }
    }

    fn poll_packet(
        &self,
        cx: &mut Context<'_>,
        destination: &CustomAddr,
        source: Option<&CustomAddr>,
        contents: &[u8],
    ) -> Poll<io::Result<()>> {
        let Some((via, link)) = relay_via_bytes(destination).and_then(|via| self.relay.link(via))
        else {
            return Poll::Ready(Err(io::ErrorKind::NotConnected.into()));
        };
        if source.is_some_and(|source| source != &relay_address(via, link.route)) {
            return Poll::Ready(Err(io::ErrorKind::AddrNotAvailable.into()));
        }
        if !wire::valid_payload_len(contents.len()) {
            return Poll::Ready(Err(io::ErrorKind::InvalidInput.into()));
        }
        let route = destination.data()[32..]
            .try_into()
            .expect("validated MID1 address");
        let mut sending = self.sending.lock().unwrap();
        sending.retain(|_, (link, _)| link.live());
        let binding = (destination.clone(), source.cloned());
        let (waiting_link, mut sender) = sending
            .remove(&binding)
            .unwrap_or_else(|| (link.clone(), PollSender::new(link.outbound.clone())));
        match sender.poll_reserve(cx) {
            Poll::Pending => {
                sending.insert(binding, (waiting_link, sender));
                Poll::Pending
            }
            Poll::Ready(Err(_)) => Poll::Ready(Err(io::ErrorKind::NotConnected.into())),
            Poll::Ready(Ok(())) => {
                if !waiting_link.live() {
                    return Poll::Ready(Err(io::ErrorKind::NotConnected.into()));
                }
                Poll::Ready(
                    sender
                        .send_item(Packet {
                            route,
                            bytes: contents.to_vec(),
                        })
                        .map_err(|_| io::ErrorKind::NotConnected.into()),
                )
            }
        }
    }
}

impl CustomSender for MemberSender {
    fn cancel_pending(&self, remote: &CustomAddr, local: Option<&CustomAddr>) {
        self.sending
            .lock()
            .unwrap()
            .remove(&(remote.clone(), local.cloned()));
    }

    fn independent_sender(&self) -> Option<Arc<dyn CustomSender>> {
        Some(Arc::new(Self::new(self.relay.clone())))
    }

    fn is_valid_send_addr(&self, address: &CustomAddr) -> bool {
        self.relay.permits_address(address)
    }

    fn can_bootstrap_connection(&self, address: &CustomAddr) -> bool {
        self.relay.permits_address(address)
    }

    fn poll_send(
        &self,
        cx: &mut Context<'_>,
        destination: &CustomAddr,
        source: Option<&CustomAddr>,
        transmit: &Transmit<'_>,
    ) -> Poll<io::Result<()>> {
        self.poll_packet(cx, destination, source, transmit.contents)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod receive_queue_tests {
    use super::*;
    use iroh::{Endpoint, endpoint::presets};
    use std::net::Ipv4Addr;

    #[test]
    fn relay_can_bind_again_after_the_previous_endpoint_is_dropped() {
        let relay = MemberRelay::new(true);
        let endpoint = relay.bind().unwrap();
        assert_eq!(
            relay.bind().err().unwrap().kind(),
            io::ErrorKind::AlreadyExists
        );
        drop(endpoint);
        let replacement = relay.bind().unwrap();
        assert_eq!(
            relay.bind().err().unwrap().kind(),
            io::ErrorKind::AlreadyExists
        );
        drop(replacement);
        assert!(relay.bind().is_ok());
    }

    async fn attach_packet_reader(
        relay: &MemberRelay,
        client: &MemberConnection,
        server: &MemberConnection,
    ) -> (CustomAddr, MemberStream) {
        let local = client.open_relay_bi().await.unwrap();
        let mut peer = server.accept_bi().await.unwrap();
        let accept = async {
            let (send, recv) = peer.streams();
            let mut hello = [0; 20];
            recv.read_exact(&mut hello).await.unwrap();
            assert_eq!(&hello[..4], wire::MAGIC);
            send.write_all(wire::MAGIC).await.unwrap();
            let mut ready = [0];
            recv.read_exact(&mut ready).await.unwrap();
            assert_eq!(ready, [1]);
            hello[4..].try_into().unwrap()
        };
        let (attached, route) = timeout(STREAM_SETUP, async {
            tokio::join!(relay.attach(client, local), accept)
        })
        .await
        .unwrap();
        attached.unwrap();
        (relay_address(client.remote_id(), route), peer)
    }

    #[tokio::test]
    async fn shared_sender_requires_a_live_member_and_current_source_route() {
        let (a, b, client, server) =
            crate::member_service::tests::pair_with_receive_window(None).await;
        let relay = MemberRelay::new(true);
        let _endpoint = relay.bind().unwrap();
        let sender = MemberSender::new(relay.clone());
        let _outer = relay.track(&client);
        let (original, mut peer) = attach_packet_reader(&relay, &client, &server).await;
        let route = [0x73; 16];
        let destination = relay_address(client.remote_id(), route);
        let payload = b"owned test packet";
        let send = async |destination: &CustomAddr, source: &CustomAddr| {
            timeout(
                STREAM_SETUP,
                std::future::poll_fn(|cx| {
                    sender.poll_packet(cx, destination, Some(source), payload)
                }),
            )
            .await
            .unwrap()
        };
        let expect_packet = async |peer: &mut MemberStream| {
            let recv = peer.streams().1;
            timeout(STREAM_SETUP, async {
                let mut header = [0; 18];
                recv.read_exact(&mut header).await.unwrap();
                assert_eq!(wire::parse_header(&header).unwrap(), (route, payload.len()));
                let mut received = vec![0; payload.len()];
                recv.read_exact(&mut received).await.unwrap();
                assert_eq!(received, payload);
            })
            .await
            .unwrap();
        };

        let unknown = relay_address(a.id(), route);
        let malformed = (0..=u8::MAX)
            .map(|byte| [byte; 32])
            .find(|key| EndpointId::from_bytes(key).is_err())
            .unwrap();
        let malformed = CustomAddr::from_parts(
            wire::DATA_TRANSPORT_ID,
            &wire::address_data(&malformed, route),
        );
        let wrong_type = CustomAddr::from_parts(wire::DATA_TRANSPORT_ID ^ 1, destination.data());
        let short = CustomAddr::from_parts(wire::DATA_TRANSPORT_ID, &destination.data()[..47]);
        for address in [&unknown, &malformed, &wrong_type, &short] {
            assert!(!sender.is_valid_send_addr(address));
            assert_eq!(
                send(address, &original).await.unwrap_err().kind(),
                io::ErrorKind::NotConnected
            );
        }
        assert_eq!(
            relay.offer(&client, &malformed).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            relay.offer(&client, &unknown).await.unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        assert!(sender.is_valid_send_addr(&destination));
        send(&destination, &original).await.unwrap();
        expect_packet(&mut peer).await;

        relay.set_enabled(false);
        assert!(!sender.is_valid_send_addr(&destination));
        assert_eq!(
            send(&destination, &original).await.unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        relay.set_enabled(true);
        let (replacement, mut peer) = attach_packet_reader(&relay, &client, &server).await;
        assert_ne!(replacement, original);
        assert!(sender.is_valid_send_addr(&destination));
        assert_eq!(
            send(&destination, &original).await.unwrap_err().kind(),
            io::ErrorKind::AddrNotAvailable
        );
        send(&destination, &replacement).await.unwrap();
        expect_packet(&mut peer).await;
        relay.set_enabled(false);
        tokio::join!(a.close(), b.close());
    }

    #[tokio::test]
    async fn retired_link_generations_share_one_bounded_receive_queue() {
        const ALPN: &[u8] = b"miocube/mid1-receive-bound/1";
        let builder = || {
            Endpoint::builder(presets::Minimal)
                .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                .relay_mode(iroh::RelayMode::Disabled)
                .bind_addr((Ipv4Addr::LOCALHOST, 0))
                .unwrap()
                .alpns(vec![ALPN.to_vec()])
        };
        let a = builder().bind().await.unwrap();
        let b = builder().bind().await.unwrap();
        let (original, remote) = timeout(Duration::from_secs(3), async {
            tokio::join!(a.connect(b.addr(), ALPN), async {
                b.accept().await.unwrap().await
            })
        })
        .await
        .unwrap();
        let original = original.unwrap();
        let remote = remote.unwrap();
        let relay = MemberRelay::new(true);
        let mut endpoint = relay.bind().unwrap();
        let incoming = relay.0.state.lock().unwrap().incoming.clone().unwrap();
        let mut generations = Vec::new();
        for generation in 0u8..128 {
            let (outbound, _) = mpsc::channel(1);
            let link = Arc::new(Link {
                route: [generation; 16],
                original: original.weak_handle(),
                stopped: CancellationToken::new(),
                outbound,
            });
            for _ in 0..wire::QUEUE_DEPTH {
                let _ = incoming.try_send(Received {
                    via: b.id(),
                    link: link.clone(),
                    packet: Packet {
                        route: [1; 16],
                        bytes: vec![generation; 64],
                    },
                });
            }
            link.stopped.cancel();
            generations.push(Arc::downgrade(&link));
            drop(link);
            assert!(
                generations
                    .iter()
                    .filter(|link| link.upgrade().is_some())
                    .count()
                    <= 1,
                "retired registrations must not each retain another receive queue's worth of packets"
            );
        }
        let mut control = original.open_uni().await.unwrap();
        control
            .write_all(b"outer control still progresses")
            .await
            .unwrap();
        control.finish().unwrap();
        let mut received = remote.accept_uni().await.unwrap();
        assert_eq!(
            received.read_to_end(128).await.unwrap(),
            b"outer control still progresses"
        );
        let mut storage = [0; wire::MAX_DATAGRAM];
        let mut bufs = [io::IoSliceMut::new(&mut storage)];
        let mut metas = [noq_udp::RecvMeta::default()];
        let mut infos = [RecvInfo::new(relay_address(b.id(), [1; 16]), None)];
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(
            endpoint
                .poll_recv(&mut cx, &mut bufs, &mut metas, &mut infos)
                .is_pending()
        );
        assert!(generations.iter().all(|link| link.upgrade().is_none()));
        let (outbound, _) = mpsc::channel(1);
        let current = Arc::new(Link {
            route: [0xff; 16],
            original: original.weak_handle(),
            stopped: CancellationToken::new(),
            outbound,
        });
        incoming
            .try_send(Received {
                via: b.id(),
                link: current.clone(),
                packet: Packet {
                    route: [1; 16],
                    bytes: b"current".to_vec(),
                },
            })
            .unwrap();
        assert!(matches!(
            endpoint.poll_recv(&mut cx, &mut bufs, &mut metas, &mut infos),
            Poll::Ready(Ok(1))
        ));
        assert_eq!(&bufs[0][..metas[0].len], b"current");
        drop(endpoint);
        assert!(
            incoming
                .try_send(Received {
                    via: b.id(),
                    link: current,
                    packet: Packet {
                        route: [1; 16],
                        bytes: vec![1]
                    },
                })
                .is_err()
        );
        original.close(0u32.into(), b"owned test ended");
        remote.close(0u32.into(), b"owned test ended");
        tokio::join!(a.close(), b.close());
    }
}

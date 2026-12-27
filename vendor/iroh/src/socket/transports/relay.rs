use std::{
    collections::{BTreeMap, btree_map::Entry},
    future::Future,
    io,
    num::NonZeroU16,
    pin::Pin,
    task::{Context, Poll},
};

#[cfg(test)]
use bytes::Bytes;
use iroh_base::{EndpointId, RelayUrl};
#[cfg(test)]
use iroh_relay::protos::relay::Datagrams;
use iroh_relay::protos::relay::PreparedDatagrams;
use n0_future::{
    ready,
    task::{self, AbortOnDropHandle},
};
use n0_watcher::Watcher as _;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::{CancellationToken, PollSender};
use tracing::{Instrument, error, info_span, warn};

use super::{RecvInfo, Transmit};
use crate::endpoint::RelayStatus;

mod actor;

#[cfg(all(not(wasm_browser), any(test, feature = "miocube-test-hooks")))]
pub use self::actor::verify_relay_send_route_does_not_substitute_other_active_relay;
pub(crate) use self::actor::{
    Config as RelayActorConfig, HomeRelayWatch, RelayConnectionFailure, RelayConnectionState,
};
use self::actor::{
    RelayActor, RelayActorMessage, RelayRecvDatagram, RelaySendItem, RelaySendRoute,
};

type RelayAddrWatcher =
    n0_watcher::Map<n0_watcher::Direct<Option<RelayStatus>>, Option<(RelayUrl, EndpointId)>>;

#[derive(Debug)]
pub(crate) struct RelayTransport {
    /// Queue to receive datagrams from relays for [`noq::AsyncUdpSocket::poll_recv`].
    relay_datagram_recv_queue: mpsc::Receiver<RelayRecvDatagram>,
    /// A datagram from the last poll_recv that didn't quite fit our buffers.
    pending_item: Option<RelayRecvDatagram>,
    actor_sender: mpsc::Sender<RelayActorMessage>,
    _actor_handle: AbortOnDropHandle<()>,
    my_relay: HomeRelayWatch,
    my_endpoint_id: EndpointId,
    resource_policy: crate::endpoint::RelayResourcePolicy,
}

impl std::fmt::Display for RelayTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RelayTransport")
    }
}

impl RelayTransport {
    pub(crate) fn new(config: RelayActorConfig, cancel_token: CancellationToken) -> Self {
        let (relay_datagram_recv_tx, relay_datagram_recv_rx) = mpsc::channel(512);

        let (actor_sender, actor_receiver) = mpsc::channel(256);

        let my_endpoint_id = config.secret_key.public();
        let my_relay = config.my_relay.clone();
        let resource_policy = config.resource_policy.clone();

        let relay_actor = RelayActor::new(config, relay_datagram_recv_tx, cancel_token);

        let actor_handle = AbortOnDropHandle::new(task::spawn(
            async move {
                relay_actor.run(actor_receiver).await;
            }
            .instrument(info_span!("relay-actor")),
        ));

        Self {
            relay_datagram_recv_queue: relay_datagram_recv_rx,
            pending_item: None,
            actor_sender,
            _actor_handle: actor_handle,
            my_relay,
            my_endpoint_id,
            resource_policy,
        }
    }

    pub(crate) fn create_sender(&self) -> RelaySender {
        RelaySender {
            actor: PollSender::new(self.actor_sender.clone()),
            routes: BTreeMap::new(),
            resource_policy: self.resource_policy.clone(),
        }
    }

    #[cfg(all(not(wasm_browser), feature = "miocube-test-hooks"))]
    pub(crate) async fn test_relay_send_isolation(
        healthy_url: RelayUrl,
        tls_config: rustls::ClientConfig,
    ) -> io::Result<()> {
        actor::test_relay_send_isolation(healthy_url, tls_config).await
    }

    #[cfg(test)]
    fn poll_recv(
        &mut self,
        cx: &mut Context,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        recv_infos: &mut [RecvInfo],
    ) -> Poll<io::Result<usize>> {
        self.poll_recv_owned(cx, bufs, metas, recv_infos, &mut [])
    }

    pub(super) fn poll_recv_owned(
        &mut self,
        cx: &mut Context,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        recv_infos: &mut [RecvInfo],
        owned: &mut [Option<bytes::BytesMut>],
    ) -> Poll<io::Result<usize>> {
        assert_eq!(bufs.len(), metas.len(), "non matching bufs & metas");
        assert_eq!(
            bufs.len(),
            recv_infos.len(),
            "non matching bufs & recv_infos"
        );
        let mut num_msgs = 0;
        // Bound the work even if every received batch is dropped. Only advance the
        // output slot when we actually fill it.
        for _ in 0..bufs.len() {
            let buf_out = &mut bufs[num_msgs];
            let meta_out = &mut metas[num_msgs];
            let recv_info = &mut recv_infos[num_msgs];
            let dm = match self.poll_recv_queue(cx) {
                Poll::Ready(Some(recv)) => recv,
                Poll::Ready(None) if num_msgs > 0 => break,
                Poll::Ready(None) => {
                    error!("relay_recv_channel closed");
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::NotConnected,
                        "connection closed",
                    )));
                }
                Poll::Pending => {
                    if num_msgs == 0 {
                        return Poll::Pending;
                    }
                    break;
                }
            };

            // Empty datagrams are valid relay traffic, but cannot contain a QUIC packet.
            // Ignore them rather than treating them as oversized segments.
            if dm.datagrams.contents.is_empty() {
                self.pending_item = None;
                continue;
            }

            // This *tries* to make the datagrams fit into our buffer by re-batching them.
            let num_segments = dm
                .datagrams
                .segment_size
                .map_or(1, |ss| buf_out.len() / u16::from(ss) as usize);
            let datagrams = dm.datagrams.take_segments(num_segments);
            let empty_now = datagrams.contents.is_empty();
            let empty_after = dm.datagrams.contents.is_empty();

            let dm = RelayRecvDatagram {
                datagrams,
                src: dm.src,
                url: dm.url.clone(),
            };

            // If `take_segments` processed the whole contents (empty_after) or none at all
            // (empty_now) we shouldn't process what's left in `self.pending_item`.
            // In the first case the remaining `pending_item` is empty and can be dropped.
            // In the second case a single segment could not fit into the buffer, future
            // calls to `poll_recv` would not change this so drop the `pending_item` with
            // the oversized segment size.
            if empty_after || empty_now {
                self.pending_item = None;
            }
            if empty_now {
                warn!(
                    noq_buf_len = buf_out.len(),
                    segment_size = ?dm.datagrams.segment_size,
                    "dropping received datagram: segment_size too large");
                continue;
            }

            if buf_out.len() < dm.datagrams.contents.len() {
                // Our receive buffer isn't big enough to process this datagram.
                // Copying it would cause a panic.
                warn!(
                    noq_buf_len = buf_out.len(),
                    datagram_len = dm.datagrams.contents.len(),
                    segment_size = ?dm.datagrams.segment_size,
                    "dropping received datagram: noq buffer too small"
                );
                // In theory we could put some logic in here to fragment the datagram in case
                // we still have enough room in our `buf_out` left to fit a couple of
                // `dm.datagrams.segment_size`es, but we *should* have cut those datagrams
                // to appropriate sizes earlier in the pipeline (just before we put them
                // into the `relay_datagram_recv_queue` in the `ActiveRelayActor`).
                // So the only case in which this happens is we receive a datagram via the relay
                // that's essentially bigger than our configured `max_udp_payload_size`.
                // In that case we drop it and let MTU discovery take over.
                continue;
            }

            meta_out.len = dm.datagrams.contents.len();
            meta_out.stride = dm
                .datagrams
                .segment_size
                .map_or(dm.datagrams.contents.len(), |s| u16::from(s) as usize);
            meta_out.ecn = None;
            meta_out.dst_ip = None;

            let contents = dm.datagrams.contents;
            if let Some(slot) = owned.get_mut(num_msgs) {
                // Shared or split allocations cannot be handed to the decryptor.
                match contents.try_into_mut() {
                    Ok(bytes) => *slot = Some(bytes),
                    Err(bytes) => buf_out[..meta_out.len].copy_from_slice(&bytes),
                }
            } else {
                buf_out[..meta_out.len].copy_from_slice(&contents);
            }

            *recv_info = RecvInfo::from_addr((dm.url, dm.src).into());
            num_msgs += 1;
        }

        // If we have any msgs to report, they are in the first `num_msgs` slots.
        if num_msgs > 0 {
            assert!(num_msgs <= metas.len());
            Poll::Ready(Ok(num_msgs))
        } else {
            if !bufs.is_empty() {
                // Every receive attempt dropped data, so we haven't polled the queue
                // to Pending. More data may still be queued, and no queue wake is
                // guaranteed. Wake to ensure another poll.
                cx.waker().wake_by_ref();
            }
            Poll::Pending
        }
    }

    pub(super) fn local_addr_watch(&self) -> RelayAddrWatcher {
        let my_endpoint_id = self.my_endpoint_id;
        self.my_relay
            .watch()
            .map(move |status| status.map(|status| (status.url().clone(), my_endpoint_id)))
    }

    pub(super) fn my_relay_status(&self) -> n0_watcher::Direct<Option<RelayStatus>> {
        self.my_relay.watch()
    }

    pub(super) fn create_network_change_sender(&self) -> RelayNetworkChangeSender {
        RelayNetworkChangeSender {
            sender: self.actor_sender.clone(),
        }
    }

    /// Makes sure we have a pending item stored, if not, it'll poll a new one from the queue.
    ///
    /// Returns a mutable reference to the stored pending item.
    #[inline]
    fn poll_recv_queue<'a>(
        &'a mut self,
        cx: &mut Context,
    ) -> Poll<Option<&'a mut RelayRecvDatagram>> {
        // Borrow checker doesn't quite understand an if let Some(_)... here
        if self.pending_item.is_some() {
            return Poll::Ready(self.pending_item.as_mut());
        }

        let item = match self.relay_datagram_recv_queue.poll_recv(cx) {
            Poll::Ready(Some(item)) => item,
            Poll::Ready(None) => return Poll::Ready(None),
            Poll::Pending => return Poll::Pending,
        };

        Poll::Ready(Some(self.pending_item.insert(item)))
    }
}

#[derive(Debug)]
pub(super) struct RelayNetworkChangeSender {
    sender: mpsc::Sender<RelayActorMessage>,
}

impl RelayNetworkChangeSender {
    pub(super) fn on_network_change(&self, report: &crate::socket::Report) {
        self.send_relay_actor(RelayActorMessage::NetworkChange {
            report: report.clone(),
        });
    }

    /// Triggers an immediate health check on relay connections after a network change.
    pub(super) fn check_connection_after_network_change(&self) {
        self.send_relay_actor(RelayActorMessage::CheckConnectionAfterNetworkChange);
    }

    pub(super) fn rebind(&self) -> io::Result<()> {
        self.send_relay_actor(RelayActorMessage::MaybeCloseRelaysOnRebind);

        Ok(())
    }

    fn send_relay_actor(&self, msg: RelayActorMessage) {
        match self.sender.try_send(msg) {
            Ok(_) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => {
                warn!("unable to send to relay actor, already closed");
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                warn!("dropping message for relay actor, channel is full");
            }
        }
    }
}

// TODO: Consider removing this wakeup machinery once noq supports multiple sockets.
/// Sender to send datagrams to the [`RelayActor`].
///
/// This includes the waker coordination required to support [`noq::UdpSender::poll_send`].
#[derive(Debug)]
pub(crate) struct RelaySender {
    actor: PollSender<RelayActorMessage>,
    // Pending routes contain no datagrams. Payloads are copied only after the
    // actual relay's existing bounded queue grants capacity.
    routes: BTreeMap<(RelayUrl, EndpointId, bool), SendRoute>,
    resource_policy: crate::endpoint::RelayResourcePolicy,
}

#[derive(Debug)]
enum SendRoute {
    Reserving(PollSender<RelayActorMessage>),
    Resolving(oneshot::Receiver<Option<RelaySendRoute>>),
    Ready {
        sender: PollSender<RelaySendItem>,
        route: RelaySendRoute,
    },
}

impl Clone for RelaySender {
    fn clone(&self) -> Self {
        Self {
            actor: self.actor.clone(),
            routes: BTreeMap::new(),
            resource_policy: self.resource_policy.clone(),
        }
    }
}

impl RelaySender {
    #[cfg(test)]
    pub(super) fn channel(capacity: usize) -> (Self, mpsc::Receiver<RelaySendItem>) {
        let (actor, mut actor_rx) = mpsc::channel(256);
        let (queue, receiver) = mpsc::channel(capacity);
        task::spawn(async move {
            let (_unavailable_tx, unavailable) = tokio::sync::watch::channel(false);
            while let Some(message) = actor_rx.recv().await {
                if let RelayActorMessage::ResolveSendRoute { url, reply, .. } = message {
                    let _ = reply.send(Some(RelaySendRoute {
                        url,
                        queue: queue.clone(),
                        unavailable: unavailable.clone(),
                    }));
                }
            }
        });
        (
            Self {
                actor: PollSender::new(actor),
                routes: BTreeMap::new(),
                resource_policy: Default::default(),
            },
            receiver,
        )
    }

    pub(super) fn is_valid_send_addr(&self, _url: &RelayUrl, _endpoint_id: &EndpointId) -> bool {
        true
    }

    /// Wait for this exact relay to report a connection failure.
    #[cfg(not(wasm_browser))]
    pub(super) async fn wait_unavailable(&self, url: RelayUrl, endpoint: EndpointId) {
        let Some(actor) = self.actor.get_ref() else {
            return;
        };
        let (reply, response) = oneshot::channel();
        if actor
            .send(RelayActorMessage::ResolveSendRoute {
                url,
                remote_endpoint: endpoint,
                exact: None,
                reply,
            })
            .await
            .is_err()
        {
            return;
        }
        let Ok(Some(route)) = response.await else {
            return;
        };
        let mut unavailable = route.unavailable;
        if *unavailable.borrow_and_update() {
            return;
        }
        while unavailable.changed().await.is_ok() {
            if *unavailable.borrow_and_update() {
                return;
            }
        }
    }

    /// Cancel only this route's lookup or queue reservation.
    pub(super) fn cancel_pending_send(
        &mut self,
        url: &RelayUrl,
        endpoint: EndpointId,
        exact: bool,
    ) {
        self.routes.remove(&(url.clone(), endpoint, exact));
    }

    pub(super) fn poll_send(
        &mut self,
        cx: &mut Context,
        dest_url: RelayUrl,
        dest_endpoint: EndpointId,
        transmit: &Transmit<'_>,
        exact: Option<std::sync::Arc<super::RelayBootstrap>>,
    ) -> Poll<io::Result<()>> {
        if exact
            .as_ref()
            .is_some_and(|route| route.released.load(std::sync::atomic::Ordering::Acquire))
        {
            self.routes.remove(&(dest_url, dest_endpoint, true));
            return Poll::Ready(Ok(()));
        }
        let key = (dest_url.clone(), dest_endpoint, exact.is_some());
        loop {
            match self.routes.entry(key.clone()) {
                Entry::Vacant(entry) => {
                    // A distinct actor reservation per route lets the caller
                    // cancel one blocked path without withdrawing another.
                    entry.insert(SendRoute::Reserving(self.actor.clone()));
                }
                Entry::Occupied(mut entry) => match entry.get_mut() {
                    SendRoute::Reserving(sender) => {
                        ready!(sender.poll_reserve(cx)).map_err(|_| closed_send_queue())?;
                        let (reply, route) = oneshot::channel();
                        sender
                            .send_item(RelayActorMessage::ResolveSendRoute {
                                url: dest_url.clone(),
                                remote_endpoint: dest_endpoint,
                                exact: exact.clone(),
                                reply,
                            })
                            .map_err(|_| closed_send_queue())?;
                        entry.insert(SendRoute::Resolving(route));
                    }
                    SendRoute::Resolving(reply) => {
                        let route =
                            ready!(Pin::new(reply).poll(cx)).map_err(|_| closed_send_queue())?;
                        let Some(route) = route else {
                            entry.remove();
                            return Poll::Ready(Ok(()));
                        };
                        entry.insert(SendRoute::Ready {
                            sender: PollSender::new(route.queue.clone()),
                            route,
                        });
                    }
                    SendRoute::Ready { sender, route } => {
                        if route.queue.is_closed()
                            || !(self
                                .resource_policy
                                .allows(&route.url, crate::endpoint::RelayResourceUse::DataRelay)
                                || self
                                    .resource_policy
                                    .allows(&route.url, crate::endpoint::RelayResourceUse::Signaling))
                        {
                            entry.remove();
                            continue;
                        }
                        if let Some(exact) = &exact
                            && let Some(watch) = exact.watch_unavailable.lock().unwrap().take()
                        {
                            let _ = watch.send(route.unavailable.clone());
                        }
                        // Independent actual-relay PollSenders let one driver
                        // register the same waker for A and B. Pending owns no
                        // old payload and does not claim that a later send won.
                        if ready!(sender.poll_reserve(cx)).is_err() {
                            // An idle actor can retire between is_closed and
                            // reserve. Keep this datagram with the caller and
                            // resolve a fresh queue on the next poll.
                            entry.remove();
                            cx.waker().wake_by_ref();
                            return Poll::Pending;
                        }
                        let item = RelaySendItem {
                            url: dest_url.clone(),
                            remote_endpoint: dest_endpoint,
                            queued_at: n0_future::time::Instant::now(),
                            frame: datagrams_from_transmit(dest_endpoint, transmit),
                            exact,
                        };
                        actor::trace_datagrams(
                            "relay-queued",
                            &dest_url,
                            dest_endpoint,
                            item.frame.datagrams(),
                        );
                        let result = sender.send_item(item).map_err(|_| closed_send_queue());
                        // The peer's presence on a substituted relay can change
                        // without any actor starting or stopping. Recheck that
                        // lookup for the next datagram, as before.
                        if route.url != dest_url {
                            entry.remove();
                        }
                        return Poll::Ready(result);
                    }
                },
            }
        }
    }
}

fn closed_send_queue() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionReset,
        "channel to relay actor is closed",
    )
}

/// Translate a UDP transmit to the `Datagrams` type for sending over the relay.
fn datagrams_from_transmit(dst: EndpointId, transmit: &Transmit<'_>) -> PreparedDatagrams {
    PreparedDatagrams::new(
        dst,
        transmit.ecn.map(|ecn| match ecn {
            noq_udp::EcnCodepoint::Ect0 => noq_proto::EcnCodepoint::Ect0,
            noq_udp::EcnCodepoint::Ect1 => noq_proto::EcnCodepoint::Ect1,
            noq_udp::EcnCodepoint::Ce => noq_proto::EcnCodepoint::Ce,
        }),
        transmit
            .segment_size
            .map(|ss| ss as u16)
            .and_then(NonZeroU16::new),
        transmit.contents,
    )
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        num::NonZeroU16,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        task::{Wake, Waker},
        time::Duration,
    };

    use iroh_base::{EndpointId, SecretKey};
    use iroh_relay::{
        RelayMap,
        tls::{CaTlsConfig, default_provider},
    };
    use tokio::task::JoinSet;
    use tracing::debug;

    use super::*;
    use crate::{defaults::staging, dns::DnsResolver, socket::transports::Addr};

    #[tokio::test(flavor = "multi_thread")]
    async fn test_relay_datagram_queue() {
        let capacity = 16;
        let (sender, mut receiver) = mpsc::channel(capacity);
        let url = staging::default_na_east_relay().url;

        let mut tasks = JoinSet::new();

        tasks.spawn({
            async move {
                let mut expected_msgs: BTreeSet<usize> = (0..capacity).collect();
                while !expected_msgs.is_empty() {
                    let datagram: RelayRecvDatagram = receiver.recv().await.unwrap();
                    let msg_num = usize::from_le_bytes(datagram.datagrams.contents.as_ref().try_into().unwrap());
                    debug!("Received {msg_num}");

                    if !expected_msgs.remove(&msg_num) {
                        panic!("Received message number {msg_num} twice or more, but expected it only exactly once.");
                    }
                }
            }
        });

        for i in 0..capacity {
            tasks.spawn({
                let sender = sender.clone();
                let url = url.clone();
                async move {
                    debug!("Sending {i}");
                    sender
                        .try_send(RelayRecvDatagram {
                            url,
                            src: EndpointId::from_bytes(&[0u8; 32]).unwrap(),
                            datagrams: Datagrams::from(&i.to_le_bytes()),
                        })
                        .unwrap();
                }
            });
        }

        // We expect all of this work to be done in 10 seconds max.
        if tokio::time::timeout(Duration::from_secs(10), tasks.join_all())
            .await
            .is_err()
        {
            panic!("Timeout - not all messages between 0 and {capacity} received.");
        }
    }

    /// Builds a [`RelayTransport`] that never actually dials a relay (its home
    /// relay watcher is left unset), just so we get a real `poll_recv` to exercise.
    fn test_relay_transport() -> (RelayTransport, mpsc::Sender<RelayRecvDatagram>) {
        let config = RelayActorConfig {
            initial_home: None,
            resource_policy: Default::default(),
            my_relay: HomeRelayWatch::default(),
            secret_key: SecretKey::from_bytes(&[7u8; 32]),
            dns_resolver: DnsResolver::new(),
            proxy_url: None,
            min_protocol_version: crate::RelayProtocolVersion::OLDEST,
            ipv6_reported: Arc::new(AtomicBool::new(false)),
            tls_config: CaTlsConfig::insecure_skip_verify()
                .client_config(default_provider())
                .expect("infallible"),
            metrics: Default::default(),
            relay_map: RelayMap::empty(),
        };
        let mut transport = RelayTransport::new(config, CancellationToken::new());
        let (sender, receiver) = mpsc::channel(16);
        transport.relay_datagram_recv_queue = receiver;
        (transport, sender)
    }

    #[derive(Default)]
    struct WakeCounter(AtomicUsize);

    impl Wake for WakeCounter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[tokio::test]
    async fn unique_relay_payload_moves_to_noq_without_touching_scratch() {
        let (mut transport, sender) = test_relay_transport();
        let contents = Bytes::from(vec![7; 12]);
        let ptr = contents.as_ptr();
        sender
            .try_send(RelayRecvDatagram {
                url: staging::default_na_east_relay().url,
                src: SecretKey::from_bytes(&[8; 32]).public(),
                datagrams: Datagrams {
                    contents,
                    segment_size: None,
                    ecn: None,
                },
            })
            .unwrap();
        let mut scratch = [0; 16];
        let mut meta = [noq_udp::RecvMeta::default()];
        let mut owned = [None];
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(matches!(
            transport.poll_recv_owned(
                &mut cx,
                &mut [io::IoSliceMut::new(&mut scratch)],
                &mut meta,
                &mut [RecvInfo::default()],
                &mut owned
            ),
            Poll::Ready(Ok(1))
        ));
        assert_eq!(owned[0].as_ref().unwrap().as_ptr(), ptr);
        assert_eq!((meta[0].len, meta[0].stride), (12, 12));
        assert_eq!(scratch, [0; 16]);
    }

    #[tokio::test]
    async fn relay_recv_outputs_are_contiguous_after_drops() {
        for (segment_size, contents) in [
            (NonZeroU16::new(2000), Bytes::from(vec![0u8; 4000])),
            (None, Bytes::from(vec![0u8; 4000])),
            (None, Bytes::new()),
        ] {
            let (mut transport, sender) = test_relay_transport();
            let url = staging::default_na_east_relay().url;
            let sources = [
                SecretKey::from_bytes(&[8u8; 32]).public(),
                SecretKey::from_bytes(&[9u8; 32]).public(),
            ];
            let messages = [
                Datagrams::from(b"first"),
                Datagrams {
                    ecn: None,
                    segment_size: NonZeroU16::new(3),
                    contents: Bytes::from_static(b"second"),
                },
            ];
            for (src, datagrams) in sources.into_iter().zip(messages.iter()) {
                sender
                    .try_send(RelayRecvDatagram {
                        url: url.clone(),
                        src,
                        datagrams: Datagrams {
                            ecn: None,
                            segment_size,
                            contents: contents.clone(),
                        },
                    })
                    .unwrap();
                sender
                    .try_send(RelayRecvDatagram {
                        url: url.clone(),
                        src,
                        datagrams: datagrams.clone(),
                    })
                    .unwrap();
            }

            let mut storage = [[0u8; 1472]; 4];
            let mut bufs = storage.each_mut().map(|buf| io::IoSliceMut::new(buf));
            let mut metas = [noq_udp::RecvMeta::default(); 4];
            let mut recv_infos: [RecvInfo; 4] = std::array::from_fn(|_| RecvInfo::default());
            let mut cx = Context::from_waker(Waker::noop());
            assert!(matches!(
                transport.poll_recv(&mut cx, &mut bufs, &mut metas, &mut recv_infos),
                Poll::Ready(Ok(2))
            ));
            for i in 0..messages.len() {
                assert_eq!(&bufs[i][..metas[i].len], &messages[i].contents[..]);
                assert_eq!(metas[i].stride, if i == 0 { 5 } else { 3 });
                assert_eq!(
                    recv_infos[i].remote(),
                    &Addr::Relay(url.clone(), sources[i])
                );
            }
        }
    }

    #[tokio::test]
    async fn relay_recv_wakes_after_exhausting_drop_budget() {
        for (segment_size, contents) in [
            (NonZeroU16::new(2000), Bytes::from(vec![0u8; 4000])),
            (None, Bytes::from(vec![0u8; 4000])),
            (None, Bytes::new()),
        ] {
            let (mut transport, sender) = test_relay_transport();
            let url = staging::default_na_east_relay().url;
            let src = SecretKey::from_bytes(&[8u8; 32]).public();
            for _ in 0..2 {
                sender
                    .try_send(RelayRecvDatagram {
                        url: url.clone(),
                        src,
                        datagrams: Datagrams {
                            ecn: None,
                            segment_size,
                            contents: contents.clone(),
                        },
                    })
                    .unwrap();
            }
            sender
                .try_send(RelayRecvDatagram {
                    url: url.clone(),
                    src,
                    datagrams: Datagrams::from(b"usable"),
                })
                .unwrap();

            let wakes = Arc::new(WakeCounter::default());
            let waker = Waker::from(wakes.clone());
            let mut cx = Context::from_waker(&waker);
            let mut storage = [[0u8; 1472]; 2];
            let mut bufs = storage.each_mut().map(|buf| io::IoSliceMut::new(buf));
            let mut metas = [noq_udp::RecvMeta::default(); 2];
            let mut recv_infos: [RecvInfo; 2] = std::array::from_fn(|_| RecvInfo::default());

            assert!(
                transport
                    .poll_recv(&mut cx, &mut bufs, &mut metas, &mut recv_infos)
                    .is_pending()
            );
            assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
            assert_eq!(transport.relay_datagram_recv_queue.len(), 1);
            assert!(matches!(
                transport.poll_recv(&mut cx, &mut bufs, &mut metas, &mut recv_infos),
                Poll::Ready(Ok(1))
            ));
            assert_eq!(&bufs[0][..metas[0].len], b"usable");
            assert_eq!(metas[0].stride, 6);
            assert_eq!(recv_infos[0].remote(), &Addr::Relay(url, src));
            assert!(
                transport
                    .poll_recv(&mut cx, &mut bufs, &mut metas, &mut recv_infos)
                    .is_pending()
            );
            assert_eq!(
                wakes.0.load(Ordering::Relaxed),
                1,
                "empty queue must not self-wake"
            );
        }
    }

    fn ready_senders(
        url: &RelayUrl,
        dest: EndpointId,
    ) -> (
        RelaySender,
        RelaySender,
        mpsc::Receiver<RelaySendItem>,
        mpsc::Receiver<RelayActorMessage>,
    ) {
        let (actor, actor_rx) = mpsc::channel(1);
        let (queue, receiver) = mpsc::channel(1);
        let (_, unavailable) = tokio::sync::watch::channel(false);
        let make_sender = || {
            let mut routes = BTreeMap::new();
            routes.insert(
                (url.clone(), dest, false),
                SendRoute::Ready {
                    sender: PollSender::new(queue.clone()),
                    route: RelaySendRoute {
                        url: url.clone(),
                        queue: queue.clone(),
                        unavailable: unavailable.clone(),
                    },
                },
            );
            RelaySender {
                actor: PollSender::new(actor.clone()),
                routes,
                resource_policy: Default::default(),
            }
        };
        (make_sender(), make_sender(), receiver, actor_rx)
    }

    #[tokio::test]
    async fn relay_pending_cancelled_actor_reservation_keeps_the_other_route() {
        let a: RelayUrl = "https://relay-a.example.invalid".parse().unwrap();
        let b: RelayUrl = "https://relay-b.example.invalid".parse().unwrap();
        let dest = SecretKey::from_bytes(&[1u8; 32]).public();
        let (actor, mut actor_rx) = mpsc::channel(1);
        actor
            .try_send(RelayActorMessage::CheckConnectionAfterNetworkChange)
            .unwrap();
        let (queue, mut receiver) = mpsc::channel(1);
        let (_unavailable_tx, unavailable) = tokio::sync::watch::channel(false);
        let mut sender = RelaySender {
            actor: PollSender::new(actor),
            routes: BTreeMap::new(),
            resource_policy: Default::default(),
        };
        let transmit = Transmit::new(b"route-b", None);
        let waker = futures_util::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(
            sender
                .poll_send(&mut cx, a.clone(), dest, &transmit, None)
                .is_pending()
        );
        assert!(
            sender
                .poll_send(&mut cx, b.clone(), dest, &transmit, None)
                .is_pending()
        );
        sender.cancel_pending_send(&a, dest, false);

        let (sent, ()) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(
                std::future::poll_fn(|cx| sender.poll_send(cx, b.clone(), dest, &transmit, None)),
                async {
                    actor_rx.recv().await.unwrap();
                    let RelayActorMessage::ResolveSendRoute { url, reply, .. } =
                        actor_rx.recv().await.unwrap()
                    else {
                        panic!("expected a route lookup");
                    };
                    assert_eq!(url, b);
                    reply
                        .send(Some(RelaySendRoute {
                            url,
                            queue,
                            unavailable,
                        }))
                        .unwrap();
                },
            )
        })
        .await
        .expect("cancelling route A blocked route B");
        sent.unwrap();
        assert_eq!(
            receiver
                .recv()
                .await
                .unwrap()
                .frame
                .datagrams()
                .contents
                .as_ref(),
            b"route-b"
        );
    }

    #[tokio::test]
    async fn woken_sender_waits_again_when_another_takes_the_slot() {
        let url: RelayUrl = "https://relay.example.invalid".parse().unwrap();
        let dest = SecretKey::from_bytes(&[1u8; 32]).public();
        let (mut first, mut second, mut receiver, _actor_rx) = ready_senders(&url, dest);
        let transmit = Transmit {
            ecn: None,
            contents: b"datagram",
            segment_size: None,
        };
        let wakes = Arc::new(WakeCounter::default());
        let waker = Waker::from(wakes.clone());
        let mut cx = Context::from_waker(&waker);

        assert!(
            first
                .poll_send(&mut cx, url.clone(), dest, &transmit, None)
                .is_ready()
        );
        assert!(
            first
                .poll_send(&mut cx, url.clone(), dest, &transmit, None)
                .is_pending()
        );
        assert!(
            second
                .poll_send(&mut cx, url.clone(), dest, &transmit, None)
                .is_pending()
        );
        receiver.recv().await.unwrap();
        assert!(wakes.0.load(Ordering::Relaxed) > 0);
        assert!(
            first
                .poll_send(&mut cx, url.clone(), dest, &transmit, None)
                .is_ready()
        );
        assert!(
            second
                .poll_send(&mut cx, url, dest, &transmit, None)
                .is_pending()
        );
    }

    #[test]
    fn waiting_senders_fail_once_receiver_drops() {
        let url: RelayUrl = "https://relay.example.invalid".parse().unwrap();
        let dest = SecretKey::from_bytes(&[1u8; 32]).public();
        let (mut first, mut second, receiver, actor_rx) = ready_senders(&url, dest);
        let transmit = Transmit {
            ecn: None,
            contents: b"datagram",
            segment_size: None,
        };
        let wakes = Arc::new(WakeCounter::default());
        let waker = Waker::from(wakes.clone());
        let mut cx = Context::from_waker(&waker);

        assert!(
            first
                .poll_send(&mut cx, url.clone(), dest, &transmit, None)
                .is_ready()
        );
        for sender in [&mut first, &mut second] {
            assert!(
                sender
                    .poll_send(&mut cx, url.clone(), dest, &transmit, None)
                    .is_pending()
            );
        }
        drop(receiver);
        drop(actor_rx);
        assert!(wakes.0.load(Ordering::Relaxed) > 0);
        for sender in [&mut first, &mut second] {
            assert!(matches!(
                sender.poll_send(&mut cx, url.clone(), dest, &transmit, None),
                Poll::Ready(Err(_))
            ));
        }
    }
}

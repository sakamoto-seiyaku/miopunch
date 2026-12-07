//! Ordinary native application streams on the node-owned member connection.
use std::{
    collections::BTreeMap,
    future::Future,
    io,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use bytes::Bytes;
use futures_util::StreamExt;
use iroh::{
    EndpointAddr, EndpointId,
    endpoint::{
        Connection, ConnectionError, MemberConnection, MemberStream, MemberStreamLease, RecvStream,
        SendStream, StreamControl, VarInt,
    },
};
use serde_json::{Value, json};
use tokio::{sync::broadcast, task::JoinSet, time::Instant};

use crate::{
    channel_stream::{Attempt, ChannelStream, MemberPair, Pairings},
    data_stream::DataStream,
    forwarding::ChannelRequest,
    native_client::ClientError,
    resources::ResourceEndpoint,
};

pub(crate) use crate::member_service::MemberService;

pub(crate) const DESKTOP_INPUT_DATAGRAM: [u8; 2] = *b"DI";
pub(crate) const DESKTOP_STREAM_DATAGRAM: [u8; 2] = *b"DS";

pub(crate) struct ServiceDatagramSender(MemberConnection);

impl ServiceDatagramSender {
    pub(crate) fn send(&self, bytes: &[u8]) -> io::Result<()> {
        let connection = self.0.connection();
        if !connection
            .max_datagram_size()
            .is_some_and(|max| bytes.len() <= max)
        {
            return Err(io::ErrorKind::Unsupported.into());
        }
        connection
            .send_datagram(Bytes::copy_from_slice(bytes))
            .map_err(io::Error::other)
    }
}

/// Serialize connection setup for a single peer, including dedicated-ALPN
/// fallback. Once a stream has opened it no longer holds the dial queue.
#[derive(Default)]
pub(crate) struct PeerDials {
    dials: Mutex<BTreeMap<EndpointId, Weak<tokio::sync::Mutex<()>>>>,
}

// Only setup callers retain this peer's queue. Borrowing the Tokio guard keeps
// it before this owner in drop order, so the last completion or cancellation
// removes the key without racing a new caller which joins the same queue.
struct PeerDial<'a> {
    dials: &'a Mutex<BTreeMap<EndpointId, Weak<tokio::sync::Mutex<()>>>>,
    peer: EndpointId,
    mutex: Option<Arc<tokio::sync::Mutex<()>>>,
}

impl Drop for PeerDial<'_> {
    fn drop(&mut self) {
        let mut dials = self.dials.lock().unwrap();
        let mutex = self.mutex.take().expect("peer setup queue owner");
        if Arc::strong_count(&mutex) == 1 {
            dials.remove(&self.peer);
        }
        // Release this caller while still holding the registry lock. Another
        // completing caller must see the updated count before deciding whether
        // it owns the last reference and can remove the weak key.
        drop(mutex);
    }
}
impl PeerDials {
    fn dial(&self, peer: EndpointId) -> PeerDial<'_> {
        let mut dials = self.dials.lock().unwrap();
        let mutex = match dials.get(&peer).and_then(Weak::upgrade) {
            Some(mutex) => mutex,
            None => {
                let mutex = Arc::new(tokio::sync::Mutex::new(()));
                dials.insert(peer, Arc::downgrade(&mutex));
                mutex
            }
        };
        PeerDial {
            dials: &self.dials,
            peer,
            mutex: Some(mutex),
        }
    }

    pub(crate) async fn connect(
        &self,
        resources: &ResourceEndpoint,
        target: EndpointAddr,
        service: MemberService,
    ) -> Result<ServiceTransport, ClientError> {
        let dial = self.dial(target.id);
        let _setup = dial.mutex.as_ref().expect("peer setup queue owner").lock().await;
        resources.connect_service(target, service).await
    }
}

fn retryable_channel_contact(error: &ClientError) -> bool {
    use crate::{connection_coordinator::ConnectError, resources::ResourceContactError};

    match error.downcast_ref::<ResourceContactError>() {
        Some(ResourceContactError::TemporarilyUnreachable { .. }
            | ResourceContactError::PathBudget(
                ConnectError::PathDeferred { .. } | ConnectError::LocalNatBudget(_),
            )) => true,
        _ => crate::business_channel::retryable(error),
    }
}

impl ResourceEndpoint {
    pub(crate) async fn connect_service(
        &self,
        target: EndpointAddr,
        service: MemberService,
    ) -> Result<ServiceTransport, ClientError> {
        self.dial_service(target, service)
            .await?
            .open(service)
            .await
    }

    /// Reuse the node-owned contact backoff through a business recovery round.
    pub(crate) async fn reconnect_channel(
        &self,
        target: EndpointAddr,
        service: MemberService,
        deadline: Instant,
        request: &ChannelRequest,
    ) -> Result<(ServiceTransport, ChannelStream, ChannelRequest), ClientError> {
        tokio::time::timeout_at(deadline, async {
            let mut previous = request.clone();
            loop {
                let result = match self.dial_service(target.clone(), service).await {
                    Ok(contact) => {
                        let result = contact.channel(service, Some(&previous)).await;
                        if result.is_err() { previous = previous.next_attempt()?; }
                        result
                    }
                    Err(error) => Err(error),
                };
                match result {
                    Ok(next) => return Ok(next),
                    Err(error) if retryable_channel_contact(&error) => {
                        tokio::time::sleep(self.member_retry_after(target.id, error.to_string()))
                            .await;
                    }
                    Err(error) => return Err(error),
                }
            }
        })
        .await
        .map_err(|_| crate::business_channel::RecoveryExpired)?
    }

    pub(crate) async fn dial_service(
        &self,
        target: EndpointAddr,
        service: MemberService,
    ) -> Result<ServiceContact, ClientError> {
        let (_, gate) = self
            .member_fusion
            .as_ref()
            .expect("native client member owner");
        let alpn = if service == MemberService::Clipboard {
            crate::clipboard::CLIPBOARD_ALPNS[0]
        } else {
            service.legacy_alpn()
        };
        let deadline = Instant::now() + crate::connection_budget::DEFAULT;
        tokio::time::timeout_at(deadline, async {
            if !matches!(
                service,
                MemberService::DesktopInput
                    | MemberService::DesktopStream
                    | MemberService::DesktopStreamMedia
                    | MemberService::DesktopStreamAudio
            )
                && !gate.member_contact_allowed(target.id)
                && gate.scoped_guest_contact_allowed(target.id, alpn)
            {
                return Ok(ServiceContact::Legacy(self.connect(target, alpn).await?));
            }
            match self.connect_member(target.clone(), deadline).await {
                Ok(connection) => Ok(ServiceContact::Member(connection)),
                // Browser nodes still advertise the dedicated application ALPNs.
                Err(error)
                    if error.kind() == io::ErrorKind::Unsupported
                        && service == MemberService::Clipboard =>
                {
                    Ok(ServiceContact::Legacy(self.connect(target, alpn).await?))
                }
                Err(error) => Err(error.into()),
            }
        })
        .await?
    }
}

pub(crate) enum ServiceContact {
    Legacy(Connection),
    Member(MemberConnection),
}

impl ServiceContact {
    pub(crate) async fn channel(
        &self,
        service: MemberService,
        previous: Option<&ChannelRequest>,
    ) -> Result<(ServiceTransport, ChannelStream, ChannelRequest), ClientError> {
        match self {
            Self::Member(connection) => {
                let (pair, request) = MemberPair::open(connection, service, previous).await?;
                let transport = ServiceTransport::paired(connection, pair);
                let stream = transport.take_channel()?.expect("constructed paired channel");
                Ok((transport, stream, request))
            }
            Self::Legacy(connection) if service == MemberService::TerminalChannel => {
                let (stream, request) = crate::channel_stream::open_scoped_terminal(connection, previous).await?;
                Ok((connection.clone().into(), stream, request))
            }
            Self::Legacy(_) => Err(io::Error::from(io::ErrorKind::Unsupported).into()),
        }
    }

    pub(crate) async fn open(
        &self,
        service: MemberService,
    ) -> Result<ServiceTransport, ClientError> {
        match self {
            Self::Legacy(connection) => Ok(connection.clone().into()),
            Self::Member(connection) => Ok(ServiceTransport::member(
                connection,
                service.open(connection).await?,
            )),
        }
    }

    pub(crate) fn status(&self) -> Value {
        match self {
            Self::Legacy(connection) => crate::native_client::path_status(connection),
            Self::Member(connection) => path_status(connection),
        }
    }

    pub(crate) fn end_legacy(&self, reason: &[u8]) {
        if let Self::Legacy(connection) = self {
            connection.close(0u32.into(), reason);
        }
    }
}

#[derive(Clone)]
pub(crate) enum ServiceTransport {
    Legacy(Connection),
    Member(Arc<ServiceStream>),
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum PeerStreamEnd {
    ReleasedReader,
    Disconnected,
}

pub(crate) struct ServiceStream {
    // Release the unopened fence before either raw QUIC half.
    paired: Option<PairedControl>,
    connection: MemberConnection,
    stream: String,
    halves: Mutex<Option<(SendStream, RecvStream)>>,
    control: StreamControl,
    id: (usize, Option<u64>),
    _lease: MemberStreamLease,
}

struct PairedControl {
    opening: Mutex<Option<crate::channel_stream::CarrierFence>>,
    halves: Mutex<Option<(SendStream, RecvStream)>>,
    control: StreamControl,
    attempt: Attempt,
    id: u64,
}

impl From<Connection> for ServiceTransport {
    fn from(connection: Connection) -> Self {
        Self::Legacy(connection)
    }
}

impl ServiceTransport {
    fn member(connection: &MemberConnection, stream: MemberStream) -> Self {
        Self::member_stream(connection, stream, None)
    }

    fn paired(connection: &MemberConnection, pair: MemberPair) -> Self {
        let control = pair.control.control();
        let opening = crate::channel_stream::CarrierFence::new(pair.data.control(), control.clone(), crate::channel_stream::REPLACE_CARRIER);
        let (send, recv, _) = pair.control.into_parts();
        let id = send.id().into();
        let paired = PairedControl { opening: Mutex::new(Some(opening)), halves: Mutex::new(Some((send, recv))), control, attempt: pair.attempt, id };
        Self::member_stream(connection, pair.data, Some(paired))
    }

    fn member_stream(connection: &MemberConnection, stream: MemberStream, paired: Option<PairedControl>) -> Self {
        let control = stream.control();
        let (send, recv, lease) = stream.into_parts();
        let id = (connection.stable_id(), Some(send.id().into()));
        Self::Member(Arc::new(ServiceStream {
            connection: connection.clone(),
            stream: send.id().to_string(),
            halves: Mutex::new(Some((send, recv))),
            control,
            id,
            _lease: lease,
            paired,
        }))
    }

    pub(crate) fn take_channel(&self) -> io::Result<Option<ChannelStream>> {
        let Self::Member(stream) = self else { return Ok(None); };
        let Some(paired) = &stream.paired else { return Ok(None); };
        let data = stream.halves.lock().unwrap().take()
            .ok_or_else(|| io::Error::other("service channel already opened"))?;
        let (send, recv) = paired.halves.lock().unwrap().take().expect("paired control");
        let carrier = ChannelStream::new(data, DataStream::from_parts(send, recv), paired.attempt);
        paired.opening.lock().unwrap().take().expect("paired opening").disarm();
        Ok(Some(carrier))
    }

    pub(crate) fn is_member(&self) -> bool {
        matches!(self, Self::Member(_))
    }

    pub(crate) fn clipboard_transport_version(&self) -> crate::clipboard::WireVersion {
        use crate::clipboard::{VERSION_V1, VERSION_V2, WireVersion};
        match self {
            Self::Legacy(connection) if connection.alpn() == VERSION_V1.as_bytes() => WireVersion::Text,
            Self::Legacy(connection) if connection.alpn() == VERSION_V2.as_bytes() => WireVersion::Rich,
            _ => WireVersion::Files, // Also negotiated by Hello on fused and historical /2 carriers.
        }
    }

    pub(crate) fn member_connection(&self) -> Option<MemberConnection> {
        match self {
            Self::Legacy(_) => None,
            Self::Member(stream) => Some(stream.connection.clone()),
        }
    }

    pub(crate) fn datagram_sender(&self, size: usize) -> Option<ServiceDatagramSender> {
        let member = self.member_connection()?;
        (member.connection().max_datagram_size()? >= size).then_some(ServiceDatagramSender(member))
    }

    pub(crate) fn network_interrupted(&self) -> bool {
        let reason = match self {
            Self::Legacy(connection) => connection.close_reason(),
            Self::Member(stream) => stream.connection.close_reason(),
        };
        matches!(
            reason,
            Some(ConnectionError::TimedOut | ConnectionError::Reset)
        ) || matches!(self, Self::Member(stream) if stream.connection.was_superseded())
    }

    pub(crate) fn remote_id(&self) -> EndpointId {
        match self {
            Self::Legacy(connection) => connection.remote_id(),
            Self::Member(stream) => stream.connection.remote_id(),
        }
    }

    pub(crate) fn status(&self) -> Value {
        match self {
            Self::Legacy(connection) => crate::native_client::path_status(connection),
            Self::Member(stream) => {
                let mut status = path_status(&stream.connection);
                status["stream"] = json!(stream.stream);
                if let Some(paired) = &stream.paired {
                    status["control_stream"] = json!(paired.id.to_string());
                }
                status
            }
        }
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    pub(crate) fn test_interrupt_channel_control(&self) -> bool {
        let Self::Member(flow) = self else { return false };
        let Some(paired) = &flow.paired else { return false };
        paired.control.abort(crate::channel_stream::REPLACE_CARRIER.into());
        true
    }

    pub(crate) fn same_flow(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Legacy(a), Self::Legacy(b)) => a.stable_id() == b.stable_id(),
            (Self::Member(a), Self::Member(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    pub(crate) fn flow_id(&self) -> (usize, Option<u64>) {
        match self {
            Self::Legacy(connection) => (connection.stable_id(), None),
            Self::Member(stream) => stream.id,
        }
    }

    pub(crate) async fn stream(&self, outgoing: bool) -> io::Result<DataStream> {
        match self {
            Self::Legacy(connection) if outgoing => DataStream::open(connection).await,
            Self::Legacy(connection) => DataStream::accept(connection).await,
            Self::Member(_) => {
                let (send, recv) = self.stream_halves(outgoing).await?;
                Ok(DataStream::from_parts(send, recv))
            }
        }
    }

    pub(crate) async fn stream_halves(
        &self,
        outgoing: bool,
    ) -> io::Result<(SendStream, RecvStream)> {
        match self {
            Self::Legacy(connection) if outgoing => {
                connection.open_bi().await.map_err(io::Error::other)
            }
            Self::Legacy(connection) => connection.accept_bi().await.map_err(io::Error::other),
            Self::Member(stream) => stream
                .halves
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| io::Error::other("service stream already opened")),
        }
    }

    pub(crate) fn end(&self, legacy_reason: &[u8]) {
        if let Self::Legacy(connection) = self {
            connection.close(0u32.into(), legacy_reason);
        }
    }

    pub(crate) fn abort(&self, code: u32, legacy_reason: &[u8]) {
        match self {
            Self::Legacy(connection) => {
                let (code, reason) = crate::file_transfer::legacy_stop(u64::from(code), legacy_reason);
                connection.close(code, reason);
            },
            Self::Member(stream) => {
                if let Some(paired) = &stream.paired {
                    // Scoped shutdown uses the old code 0 for ordinary streams.
                    // Paired carriers reserve it for unclassified stop/drop,
                    // while code 1 explicitly ends the retained business.
                    let code = if code == 0 { 1 } else { code };
                    paired.control.abort(code.into());
                    stream.control.abort(code.into());
                } else {
                    stream.control.abort(code.into());
                }
            }
        }
    }

    pub(crate) async fn closed(&self) {
        self.peer_end().await;
    }

    pub(crate) async fn carrier_ended(&self) -> crate::business_channel::ChannelError {
        use crate::business_channel::{ChannelError, carrier_error};
        use iroh::endpoint::WriteError;

        match self {
            Self::Member(stream) => {
                let control = if let Some(paired) = &stream.paired {
                    tokio::select! {
                        code = crate::member_service::stream_end(&stream.control) => code,
                        code = crate::member_service::stream_end(&paired.control) => code,
                    }
                } else {
                    crate::member_service::stream_end(&stream.control).await
                };
                if let Some(code) = control {
                    return carrier_error(self, WriteError::Stopped(code).into());
                }
            }
            Self::Legacy(connection) => {
                connection.closed().await;
            }
        }
        carrier_error(self, io::ErrorKind::ConnectionAborted.into())
    }

    pub(crate) async fn peer_end(&self) -> PeerStreamEnd {
        match self {
            Self::Legacy(connection) => {
                connection.closed().await;
                PeerStreamEnd::Disconnected
            }
            Self::Member(stream) => {
                let ended = async {
                    match &stream.paired {
                        Some(paired) => tokio::select! {
                            code = crate::member_service::stream_end(&stream.control) => code,
                            code = crate::member_service::stream_end(&paired.control) => code,
                        },
                        None => crate::member_service::stream_end(&stream.control).await,
                    }
                };
                match ended.await {
                    Some(code) if code == 0u32.into() => PeerStreamEnd::ReleasedReader,
                    _ => PeerStreamEnd::Disconnected,
                }
            }
        }
    }

    pub(crate) async fn received(
        &self,
        legacy_reason: &[u8],
        receipt: impl Future<Output = io::Result<Vec<u8>>>,
    ) -> bool {
        match self {
            Self::Legacy(connection) => matches!(connection.closed().await,
                ConnectionError::ApplicationClosed(reason) if reason.error_code == 0u32.into() && reason.reason.as_ref() == legacy_reason),
            Self::Member(_) => receipt.await.is_ok_and(|bytes| bytes.is_empty()),
        }
    }

    pub(crate) async fn wait_for_drain(&self) {
        match self {
            Self::Legacy(connection) => {
                connection.closed().await;
            }
            Self::Member(stream) => {
                let _ = stream.control.stopped().await;
            }
        }
    }

    /// Legacy refusals keep the connection alive briefly so the peer can read
    /// the reply, but cannot occupy an operation slot beyond its deadline.
    pub(crate) async fn drain_legacy_before(&self, deadline: tokio::time::Instant) {
        if let Self::Legacy(connection) = self {
            let _ = tokio::time::timeout_at(deadline, connection.closed()).await;
        }
    }

    pub(crate) fn peer_error(&self) -> Option<crate::file_transfer::FileError> {
        match self {
            Self::Legacy(connection) => crate::file_transfer::peer_error(connection),
            Self::Member(stream) => stream.control.stop_code().and_then(|code| crate::file_transfer::stop_error(code.into_inner())),
        }
    }

    pub(crate) fn peer_stop(&self) -> Option<u64> {
        let Self::Member(flow) = self else { return None };
        flow.control
            .stop_code()
            .or_else(|| flow.paired.as_ref()?.control.stop_code())
            .map(VarInt::into_inner)
    }
}

impl crate::file_transfer::FileTransport for ServiceTransport {
    fn status(&self) -> Value {
        self.status()
    }
    fn abort(&self, code: u32, reason: &[u8]) {
        self.abort(code, reason);
    }
    fn peer_error(&self) -> Option<crate::file_transfer::FileError> {
        self.peer_error()
    }
    fn peer_stop(&self) -> Option<u64> {
        ServiceTransport::peer_stop(self)
    }
    async fn closed(&self) {
        ServiceTransport::closed(self).await;
    }
}

#[derive(Clone)]
pub(crate) struct MemberServices {
    pub(crate) link_probes: Arc<crate::native_link_throughput::Probes>,
    pub(crate) resources: Arc<ResourceEndpoint>,
    pub(crate) member_contacts: Option<Arc<crate::member_contacts::MemberContacts>>,
    pub(crate) member_relay: crate::member_relay_provider::MemberRelayProvider,
    pub(crate) relay_budget: Duration,
    pub(crate) terminal: Arc<crate::native_terminal::NativeTerminal>,
    pub(crate) files: Arc<crate::native_file_transfer::NativeFiles>,
    pub(crate) forwarding: Arc<crate::native_forwarding::NativeForwarding>,
    pub(crate) web: Arc<crate::native_web::NativeWeb>,
    pub(crate) clipboard: Arc<crate::native_clipboard::NativeClipboard>,
    pub(crate) desktop_input: Arc<crate::native_desktop_input::NativeDesktopInput>,
    pub(crate) desktop_stream: Arc<crate::desktop_stream_experiment::Provider>,
    pub(crate) node: Arc<tokio::sync::Mutex<crate::native_network::NativeNetwork>>,
    pub(crate) policies: Arc<tokio::sync::Mutex<crate::native_services::NativeServices>>,
}

pub(crate) async fn receive(
    connection: MemberConnection,
    services: MemberServices,
    mut path_events: iroh::endpoint::PathEventStream,
) {
    use crate::shared_member_relay::{ATTACH, FIND, OFFER, read_operation};
    let relay = &services.member_relay;
    let needs_relay = || !connection.has_qualified_direct() && !relay.forwards_on(&connection);
    let relay_paths = relay.transport.maintain(&connection, services.relay_budget, needs_relay, |address| {
        connection.learn_member_relay_candidate(address);
        std::future::ready(())
    });
    let learning = async {
        while let Some(event) = path_events.next().await {
            if let Some(contacts) = &services.member_contacts
                && let Err(error) = contacts.observe_event(connection.remote_id(), event).await
            {
                eprintln!("could not save retired member path: {error}");
            }
        }
    };
    let (desktop_datagrams, _) = broadcast::channel::<Bytes>(64);
    let datagrams = async {
        while let Ok(packet) = connection.connection().read_datagram().await {
            if packet.starts_with(&DESKTOP_INPUT_DATAGRAM) {
                let _ = desktop_datagrams.send(packet);
            } else if packet.starts_with(&DESKTOP_STREAM_DATAGRAM) {
                services
                    .desktop_stream
                    .receive_datagram(connection.remote_id(), packet);
            }
        }
    };
    let business = async {
        let mut handlers = JoinSet::new();
        let pairs = Arc::new(Pairings::default());
        loop {
            tokio::select! {
                _ = connection.closed() => break,
                _ = handlers.join_next(), if !handlers.is_empty() => {},
                result = connection.incoming_bi(), if handlers.len() < 100 => {
                    let Ok(incoming) = result else { break };
                    let connection = connection.clone();
                    let services = services.clone();
                    let pairs = pairs.clone();
                    let desktop_datagrams = desktop_datagrams.clone();
                    handlers.spawn(async move {
                        let budget = Duration::from_secs(60);
                        let opening = tokio::time::Instant::now();
                        let Ok(Ok(mut stream)) = tokio::time::timeout(budget, incoming.accept_unclassified()).await else { return };
                        if stream.is_relay() {
                            let relay = &services.member_relay;
                            match read_operation(&mut stream).await {
                                Ok(FIND) => { let _ = relay.find(&connection, stream).await; }
                                Ok(ATTACH) => { let _ = relay.transport.attach(&connection, stream).await; }
                                Ok(OFFER) if !connection.has_qualified_direct() => {
                                    if let Ok(address) = relay.transport.receive_offer(&connection, stream).await {
                                        connection.learn_member_relay_candidate(address);
                                    }
                                }
                                _ => {}
                            }
                            return;
                        }
                        let Ok(Ok((service, stream))) = tokio::time::timeout(
                            budget.saturating_sub(opening.elapsed()), MemberService::classify(stream)
                        ).await else { return };
                        if let MemberService::Ping = service {
                            let _ = crate::member_service::serve_ping(stream, Duration::from_secs(5)).await;
                            return;
                        }
                        if let MemberService::LinkThroughput = service {
                            services.link_probes.serve(&connection, &services.resources, stream).await;
                            return;
                        }
                        let stream = if service.paired() {
                            let Ok(Ok(Some(pair))) = tokio::time::timeout(
                                budget.saturating_sub(opening.elapsed()),
                                pairs.match_stream(service, stream,
                                    #[cfg(feature = "nat-lab-test-hooks")]
                                    &services.terminal.pairing_fault,
                                )
                            ).await else { return };
                            ServiceTransport::paired(&connection, pair)
                        } else {
                            ServiceTransport::member(&connection, stream)
                        };
                        match service {
                            MemberService::FileChannel => services.files.receive(stream),
                            MemberService::Files => {}, // Members must use paired file streams.
                            MemberService::Terminal | MemberService::TerminalChannel => { let _ = services.terminal.receive(stream).await; }
                            MemberService::TcpForward | MemberService::TcpChannel => { let _ = services.forwarding.receive(stream, crate::forwarding::Protocol::Tcp).await; }
                            MemberService::UdpForward => { let _ = services.forwarding.receive(stream, crate::forwarding::Protocol::Udp).await; }
                            MemberService::Web => { let _ = services.web.receive(stream).await; }
                            MemberService::Clipboard => {
                                let _ = services.clipboard.receive(stream).await;
                            }
                            MemberService::ClipboardFileChannel => {
                                services.clipboard.receive_file_channel(stream);
                            }
                            MemberService::DesktopInput => { let _ = services.desktop_input.receive(stream, &desktop_datagrams).await; }
                            MemberService::DesktopStream => services.desktop_stream.receive(stream).await,
                            MemberService::DesktopStreamMedia => services.desktop_stream.receive_media(stream).await,
                            MemberService::DesktopStreamAudio => services.desktop_stream.receive_audio(stream).await,
                            MemberService::LinkThroughputChannel => services.link_probes.serve_channel(stream).await,
                            MemberService::Ping | MemberService::LinkThroughput => unreachable!("handled before service stream dispatch"),
                        }
                    });
                }
            }
        }
    };
    // Connection closure wakes business before the remote actor publishes its
    // final path statistics. Let the existing event stream finish naturally.
    let clipboard = services.clipboard.member_connected(connection.remote_id());
    tokio::join!(business, learning, clipboard, relay_paths, datagrams);
}

pub(crate) fn path_status(connection: &MemberConnection) -> Value {
    let mut status = json!({"peer":connection.remote_id().to_string(), "connection":connection.stable_id(),
        "initial_data_path":connection.initial_data_path(),
        "paths":connection.paths().iter().map(|path| {
            let stats = path.stats();
            json!({"id":path.id().to_string(),"remote":path.remote_addr(),
            "local":format!("{:?}",path.local_addr()),
            "selected":path.is_selected(),"tx_bytes":stats.udp_tx.bytes,"rx_bytes":stats.udp_rx.bytes,
            "tx_datagrams":stats.udp_tx.datagrams,"rx_datagrams":stats.udp_rx.datagrams,
            "cwnd_bytes":stats.cwnd,"in_flight_bytes":stats.bytes_in_flight,"pto_count":stats.pto_count,
            "probe_timeout_us":stats.probe_timeout.as_micros(),"lost_packets":stats.lost_packets,
            "congestion_events":stats.congestion_events,
            "tx_data_blocked":stats.frame_tx.data_blocked,"rx_data_blocked":stats.frame_rx.data_blocked,
            "tx_stream_data_blocked":stats.frame_tx.stream_data_blocked,
            "rx_stream_data_blocked":stats.frame_rx.stream_data_blocked,
            "rx_stream_frames":stats.frame_rx.stream,"tx_stream_frames":stats.frame_tx.stream,
            "rtt_us":stats.rtt.as_micros(),
            "last_ack_age_ms":stats.acknowledgment.map(|ack| ack.received_at.elapsed().as_millis())})
        }).collect::<Vec<_>>()});
    if let Some(round) = connection.udp_traversal()
        && let Some((matched, matched_at)) = round.first_match
        && let Some((path, ack)) = round.validated
    {
        status["enhanced_udp"] = json!({
            "round":hex::encode(round.round), "connection":round.connection_id,
            "path":path.to_string(), "peer":matched.remote, "binding":matched.local_addr,
            "socket":format!("{:?}", matched.local_socket_id),
            "fresh_ack":ack.sent_at >= matched_at,
            "selected_round":round.outcome == Some(Ok(())),
            "learned":round.learned,
        });
    }
    status
}

impl crate::business_channel::ChannelTransport for ServiceTransport {
    fn network_interrupted(&self) -> bool {
        ServiceTransport::network_interrupted(self)
    }
}

//! Ordinary native application streams on the node-owned member connection.
pub(crate) mod datagram_scheduler;

use std::{
    cell::Cell,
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
        Connection, MemberConnection, MemberStream, MemberStreamLease, RecvStream, SendStream,
        StreamControl, StreamId,
    },
};
use miocube_core::transport_flow::{self, FlowEnd, classify_connection_error};
use serde_json::{Value, json};
use tokio::{sync::broadcast, task::JoinSet, time::Instant};
use tokio_util::sync::CancellationToken;

use crate::{
    channel_stream::{BoundChannel, ChannelHandle, MemberIngress, Pairings},
    data_stream::DataStream,
    forwarding::ChannelRequest,
    native_client::ClientError,
    resources::ResourceEndpoint,
};

pub(crate) use crate::member_service::MemberService;
use datagram_scheduler::DatagramScheduler;
pub(crate) use datagram_scheduler::{DatagramLease, ServiceDatagramSender};

pub(crate) const DESKTOP_INPUT_DATAGRAM: [u8; 2] = *b"DI";
use miocube_core::desktop_stream_wire::DESKTOP_STREAM_DATAGRAM;

pub(crate) const VIRTUAL_NETWORK_DATAGRAM: [u8; 2] = *b"VN";

pub(crate) struct MemberDatagramOwner {
    pub(crate) stable_id: usize,
    pub(crate) scheduler: DatagramScheduler,
}

impl MemberDatagramOwner {
    pub(crate) fn mount(connection: &MemberConnection, cancel: CancellationToken) -> Self {
        Self {
            stable_id: connection.stable_id(),
            scheduler: DatagramScheduler::spawn_for_connection(
                connection.connection().clone(),
                cancel,
            ),
        }
    }
}

impl Drop for MemberDatagramOwner {
    fn drop(&mut self) {
        // VN can still hold a strong scheduler while its old session drains.
        self.scheduler.shutdown();
    }
}

// connect_member invokes the installer synchronously before returning either
// a reused or a fresh connection. Its callback returns (), so pass the weak
// lease back in a single slot scoped to this dial future, never to the thread.
tokio::task_local! {
    static DIAL_DATAGRAMS: Cell<Option<(usize, DatagramLease)>>;
}

pub(crate) fn hand_off_datagrams(stable_id: usize, lease: DatagramLease) {
    let _ = DIAL_DATAGRAMS.try_with(|slot| slot.set(Some((stable_id, lease))));
}

/// Serialize acquisition only. Stream credit belongs to the individual caller.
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

    async fn acquire<T>(
        &self,
        peer: EndpointId,
        deadline: Instant,
        contact: impl FnOnce() -> T,
    ) -> Result<T::Output, ClientError>
    where
        T: Future,
    {
        require_time(deadline)?;
        let dial = self.dial(peer);
        let mutex = dial.mutex.as_ref().expect("peer setup queue owner");
        let _setup = tokio::time::timeout_at(deadline, mutex.lock()).await?;
        require_time(deadline)?;
        Ok(tokio::time::timeout_at(deadline, contact()).await?)
    }

    pub(crate) async fn connect_until(
        &self,
        resources: &ResourceEndpoint,
        target: EndpointAddr,
        service: MemberService,
        caller: Instant,
    ) -> Result<ServiceTransport, ClientError> {
        let deadline = caller.min(resources.contact_deadline());
        let contact = self
            .acquire(target.id, deadline, || {
                resources.dial_service_until(target, service, deadline)
            })
            .await??;
        require_time(deadline)?;
        tokio::time::timeout_at(deadline, contact.open(service)).await?
    }
}

fn require_time(deadline: Instant) -> io::Result<()> {
    crate::connection_budget::remaining_at(deadline, Instant::now())
        .map(|_| ())
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}

fn retryable_channel_contact(error: &ClientError) -> bool {
    use crate::{connection_coordinator::ConnectError, resources::ResourceContactError};

    match error.downcast_ref::<ResourceContactError>() {
        Some(
            ResourceContactError::TemporarilyUnreachable { .. }
            | ResourceContactError::PathBudget(
                ConnectError::PathDeferred { .. } | ConnectError::LocalNatBudget(_),
            ),
        ) => true,
        _ => crate::business_channel::retryable(error),
    }
}

impl ResourceEndpoint {
    pub(crate) async fn connect_service(
        &self,
        target: EndpointAddr,
        service: MemberService,
    ) -> Result<ServiceTransport, ClientError> {
        let deadline = self.contact_deadline();
        let contact = self.dial_service_until(target, service, deadline).await?;
        require_time(deadline)?;
        tokio::time::timeout_at(deadline, contact.open(service)).await?
    }

    /// Reuse the node-owned contact backoff through a business recovery round.
    pub(crate) async fn reconnect_channel(
        &self,
        target: EndpointAddr,
        service: MemberService,
        deadline: Instant,
        request: &ChannelRequest,
    ) -> Result<(ServiceTransport, BoundChannel, ChannelRequest), ClientError> {
        tokio::time::timeout_at(deadline, async {
            let mut previous = request.clone();
            loop {
                require_time(deadline).map_err(|_| crate::business_channel::RecoveryExpired)?;
                let result = match self
                    .dial_service_until(target.clone(), service, deadline)
                    .await
                {
                    Ok(contact) => {
                        require_time(deadline)
                            .map_err(|_| crate::business_channel::RecoveryExpired)?;
                        let result = contact.channel(service, Some(&previous)).await;
                        if result.is_err() {
                            previous = previous.next_attempt()?;
                        }
                        result
                    }
                    Err(error) => Err(error),
                };
                require_time(deadline).map_err(|_| crate::business_channel::RecoveryExpired)?;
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
        let deadline = self.contact_deadline();
        self.dial_service_until(target, service, deadline).await
    }

    pub(crate) async fn dial_service_until(
        &self,
        target: EndpointAddr,
        service: MemberService,
        deadline: Instant,
    ) -> Result<ServiceContact, ClientError> {
        let deadline = deadline.min(self.contact_deadline());
        require_time(deadline)?;
        let (_, gate) = self
            .member_fusion
            .as_ref()
            .expect("native client member owner");
        tokio::time::timeout_at(deadline, async {
            if matches!(
                service,
                MemberService::DesktopInput | MemberService::DesktopStream
            ) {
                return DIAL_DATAGRAMS
                    .scope(Cell::new(None), async {
                        let connection = self.connect_member(target, deadline).await?;
                        let lease = DIAL_DATAGRAMS
                            .with(Cell::take)
                            .filter(|(id, _)| *id == connection.stable_id())
                            .map(|(_, lease)| lease)
                            .unwrap_or_default();
                        Ok(ServiceContact::Desktop(connection, lease))
                    })
                    .await;
            }
            dial_scoped_service(
                gate,
                target,
                service,
                |target| async move {
                    Ok(ServiceContact::Member(
                        self.connect_member(target, deadline).await?,
                    ))
                },
                |target, alpn| async move {
                    Ok(ServiceContact::Legacy(
                        self.connect_until(target, alpn, deadline).await?,
                    ))
                },
            )
            .await
        })
        .await?
    }
}

// Decide the route before dialing. A failed member dial cannot change the
// peer's authorization scope, even when the fused ALPN is unsupported.
async fn dial_scoped_service<T, M, G>(
    gate: &crate::admission_gate::AdmissionGate,
    target: EndpointAddr,
    service: MemberService,
    member: impl FnOnce(EndpointAddr) -> M,
    guest: impl FnOnce(EndpointAddr, &'static [u8]) -> G,
) -> Result<T, ClientError>
where
    M: Future<Output = Result<T, ClientError>>,
    G: Future<Output = Result<T, ClientError>>,
{
    if service == MemberService::NotificationsChannel {
        if !gate.member_contact_allowed(target.id) {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied).into());
        }
        return member(target).await;
    }
    let alpn = if service == MemberService::Clipboard {
        crate::clipboard::CLIPBOARD_ALPNS[0]
    } else {
        service.legacy_alpn()
    };
    if !matches!(
        service,
        MemberService::DesktopStreamMedia | MemberService::DesktopStreamAudio
    ) && !gate.member_contact_allowed(target.id)
        && gate.scoped_guest_contact_allowed(target.id, alpn)
    {
        guest(target, alpn).await
    } else {
        member(target).await
    }
}

pub(crate) enum ServiceContact {
    Legacy(Connection),
    Member(MemberConnection),
    Desktop(MemberConnection, DatagramLease),
}

impl ServiceContact {
    pub(crate) fn is_member(&self) -> bool {
        matches!(self, Self::Member(_))
    }

    pub(crate) async fn channel(
        &self,
        service: MemberService,
        previous: Option<&ChannelRequest>,
    ) -> Result<(ServiceTransport, BoundChannel, ChannelRequest), ClientError> {
        match self {
            Self::Member(connection) => {
                let (handle, stream, request) =
                    BoundChannel::open_member(connection, service, previous).await?;
                let transport = ServiceTransport::paired(connection, handle, None);
                Ok((transport, stream, request))
            }
            Self::Legacy(connection) if service == MemberService::TerminalChannel => {
                let (stream, request) =
                    crate::channel_stream::open_scoped_terminal(connection, previous).await?;
                Ok((connection.clone().into(), stream, request))
            }
            Self::Legacy(_) | Self::Desktop(..) => {
                Err(io::Error::from(io::ErrorKind::Unsupported).into())
            }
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
                DatagramLease::default(),
            )),
            Self::Desktop(connection, lease) => Ok(ServiceTransport::member(
                connection,
                service.open(connection).await?,
                lease.clone(),
            )),
        }
    }

    pub(crate) fn status(&self) -> Value {
        match self {
            Self::Legacy(connection) => crate::native_client::path_status(connection),
            Self::Member(connection) | Self::Desktop(connection, _) => path_status(connection),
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

#[cfg(feature = "nat-lab-test-hooks")]
#[derive(Default)]
pub(crate) struct ReadyHook {
    paused: std::sync::atomic::AtomicBool,
    changed: tokio::sync::Notify,
}

#[cfg(feature = "nat-lab-test-hooks")]
impl ReadyHook {
    pub(crate) fn set_paused(&self, paused: bool) {
        self.paused
            .store(paused, std::sync::atomic::Ordering::SeqCst);
        self.changed.notify_waiters();
    }

    // The provider calls this hook with a fresh borrow for each carrier.
    // Own both handles so the Send future is independent of that borrow.
    pub(crate) async fn wait(
        self: Arc<Self>,
        transport: ServiceTransport,
    ) -> Result<(), crate::business_channel::ChannelError> {
        loop {
            let changed = self.changed.notified();
            if !self.paused.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(());
            }
            tokio::select! {
                _ = changed => {},
                end = transport.flow_end() => {
                    return Err(crate::business_channel::carrier_end(&transport, end));
                }
            }
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum PeerStreamEnd {
    ReleasedReader,
    Disconnected,
}

pub(crate) struct ServiceStream {
    connection: MemberConnection,
    id: StreamId,
    kind: ServiceKind,
}

enum ServiceKind {
    Single {
        datagrams: DatagramLease,
        halves: Mutex<Option<(SendStream, RecvStream)>>,
        control: StreamControl,
        _lease: MemberStreamLease,
    },
    Paired {
        handle: ChannelHandle,
        incoming: Mutex<Option<Box<BoundChannel>>>,
    },
}

impl From<Connection> for ServiceTransport {
    fn from(connection: Connection) -> Self {
        Self::Legacy(connection)
    }
}

impl ServiceTransport {
    fn member(
        connection: &MemberConnection,
        stream: MemberStream,
        datagrams: DatagramLease,
    ) -> Self {
        let control = stream.control();
        let (send, recv, lease) = stream.into_parts();
        Self::Member(Arc::new(ServiceStream {
            connection: connection.clone(),
            id: send.id(),
            kind: ServiceKind::Single {
                datagrams,
                halves: Mutex::new(Some((send, recv))),
                control,
                _lease: lease,
            },
        }))
    }

    fn paired(
        connection: &MemberConnection,
        handle: ChannelHandle,
        incoming: Option<BoundChannel>,
    ) -> Self {
        Self::Member(Arc::new(ServiceStream {
            connection: connection.clone(),
            id: handle.data_id(),
            kind: ServiceKind::Paired {
                handle,
                incoming: Mutex::new(incoming.map(Box::new)),
            },
        }))
    }

    pub(crate) fn take_channel(&self) -> io::Result<Option<BoundChannel>> {
        let Self::Member(stream) = self else {
            return Ok(None);
        };
        let ServiceKind::Paired { incoming, .. } = &stream.kind else {
            return Ok(None);
        };
        let channel = incoming
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| io::Error::other("service channel already opened"))?;
        Ok(Some(*channel))
    }

    pub(crate) fn is_member(&self) -> bool {
        matches!(self, Self::Member(_))
    }

    pub(crate) fn clipboard_transport_version(&self) -> crate::clipboard::WireVersion {
        use crate::clipboard::{VERSION_V1, VERSION_V2, WireVersion};
        match self {
            Self::Legacy(connection) if connection.alpn() == VERSION_V1.as_bytes() => {
                WireVersion::Text
            }
            Self::Legacy(connection) if connection.alpn() == VERSION_V2.as_bytes() => {
                WireVersion::Rich
            }
            _ => WireVersion::Files, // Also negotiated by Hello on fused and historical /2 carriers.
        }
    }

    pub(crate) fn member_ended(&self) -> bool {
        matches!(self, Self::Member(flow) if flow.connection.close_reason().is_some())
    }

    // Only the independent desktop streams need the member's media path.
    pub(crate) fn member_connection(&self) -> Option<MemberConnection> {
        match self {
            Self::Member(stream) if matches!(stream.kind, ServiceKind::Single { .. }) => {
                Some(stream.connection.clone())
            }
            _ => None,
        }
    }

    pub(crate) fn datagrams(&self, min_size: usize) -> Option<ServiceDatagramSender> {
        let Self::Member(stream) = self else {
            return None;
        };
        let ServiceKind::Single { datagrams, .. } = &stream.kind else {
            return None;
        };
        datagrams.sender(min_size)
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
                status["stream"] = json!(stream.id.to_string());
                if let ServiceKind::Paired { handle, .. } = &stream.kind {
                    status["control_stream"] = json!(handle.control_id().to_string());
                }
                status
            }
        }
    }

    #[cfg(feature = "nat-lab-test-hooks")]
    pub(crate) fn test_interrupt_channel_control(&self) -> bool {
        let Self::Member(flow) = self else {
            return false;
        };
        let ServiceKind::Paired { handle, .. } = &flow.kind else {
            return false;
        };
        handle.interrupt_control();
        true
    }

    pub(crate) fn flow_id(&self) -> (usize, Option<u64>) {
        match self {
            Self::Legacy(connection) => (connection.stable_id(), None),
            Self::Member(stream) => (stream.connection.stable_id(), Some(stream.id.into())),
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
            Self::Member(stream) => {
                let ServiceKind::Single { halves, .. } = &stream.kind else {
                    return Err(io::ErrorKind::InvalidInput.into());
                };
                halves
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| io::Error::other("service stream already opened"))
            }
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
                let (code, reason) =
                    crate::file_transfer::legacy_stop(u64::from(code), legacy_reason);
                connection.close(code, reason);
            }
            Self::Member(stream) => match &stream.kind {
                ServiceKind::Single { control, .. } => control.abort(code.into()),
                ServiceKind::Paired { handle, .. } => handle.abort(code.into()),
            },
        }
    }

    pub(crate) fn is_disconnected(&self) -> bool {
        match self {
            Self::Legacy(connection) => connection.close_reason().is_some(),
            Self::Member(stream) => stream.connection.close_reason().is_some(),
        }
    }

    pub(crate) async fn closed(&self) {
        self.flow_end().await;
    }

    async fn flow_end(&self) -> FlowEnd {
        match self {
            Self::Legacy(connection) => classify_connection_error(&connection.closed().await),
            Self::Member(stream) => match &stream.kind {
                ServiceKind::Single { control, .. } => {
                    transport_flow::observe_end(&stream.connection, control, None).await
                }
                ServiceKind::Paired { handle, .. } => handle.end().await,
            },
        }
    }

    pub(crate) async fn peer_end(&self) -> PeerStreamEnd {
        match self.flow_end().await {
            FlowEnd::PeerStop(0) => PeerStreamEnd::ReleasedReader,
            _ => PeerStreamEnd::Disconnected,
        }
    }

    pub(crate) async fn received(
        &self,
        legacy_reason: &[u8],
        receipt: impl Future<Output = io::Result<Vec<u8>>>,
    ) -> bool {
        match self {
            Self::Legacy(_) => matches!(
                self.flow_end().await,
                FlowEnd::ApplicationClosed { code: 0, reason } if reason.as_ref() == legacy_reason
            ),
            Self::Member(_) => receipt.await.is_ok_and(|bytes| bytes.is_empty()),
        }
    }

    pub(crate) async fn wait_for_drain(&self) {
        match self {
            Self::Legacy(connection) => {
                connection.closed().await;
            }
            Self::Member(stream) => match &stream.kind {
                ServiceKind::Single { control, .. } => {
                    let _ = control.stopped().await;
                }
                ServiceKind::Paired { handle, .. } => handle.wait_for_drain().await,
            },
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
            Self::Member(_) => self.peer_stop().and_then(crate::file_transfer::stop_error),
        }
    }

    pub(crate) fn peer_stop(&self) -> Option<u64> {
        let Self::Member(flow) = self else {
            return None;
        };
        match &flow.kind {
            ServiceKind::Single { control, .. } => transport_flow::peer_stop(control, None),
            ServiceKind::Paired { handle, .. } => handle.peer_stop(),
        }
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
    pub(crate) notifications: Arc<crate::native_notifications::NotificationRuntime>,
    pub(crate) desktop_input: Arc<crate::native_desktop_input::NativeDesktopInput>,
    pub(crate) desktop_stream: Arc<crate::desktop_stream::Provider>,
    pub(crate) virtual_network: Arc<crate::virtual_network::NativeVirtualNetwork>,
    pub(crate) node: Arc<tokio::sync::Mutex<crate::native_network::NativeNetwork>>,
    pub(crate) policies: Arc<tokio::sync::Mutex<crate::native_services::NativeServices>>,
}

pub(crate) async fn receive(
    connection: MemberConnection,
    services: MemberServices,
    mut path_events: iroh::endpoint::PathEventStream,
    scheduler: DatagramScheduler,
) {
    let relay = &services.member_relay;
    let needs_relay = || !connection.has_qualified_direct() && !relay.forwards_on(&connection);
    let relay_paths =
        relay
            .transport
            .maintain(&connection, services.relay_budget, needs_relay, |address| {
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
    let peer = connection.remote_id();
    let stable_id = connection.stable_id();
    let (desktop_datagrams, _) = broadcast::channel::<Bytes>(64);
    let lease = scheduler.lease();
    let datagrams = read_member_datagrams(
        &connection,
        &desktop_datagrams,
        |packet| services.desktop_stream.receive_datagram(peer, packet),
        |packet| {
            services
                .virtual_network
                .try_receive_datagram(peer, stable_id, packet)
        },
    );
    let vn_control = services
        .virtual_network
        .member_control(&connection, scheduler);
    let business = serve_incoming(
        &connection,
        &lease,
        #[cfg(feature = "nat-lab-test-hooks")]
        &services.terminal.pairing_fault,
        |work| {
            let services = services.clone();
            let connection = connection.clone();
            let desktop_datagrams = desktop_datagrams.clone();
            async move {
                services
                    .dispatch(&connection, work, &desktop_datagrams)
                    .await;
            }
        },
    );
    // Connection closure wakes business before the remote actor publishes its
    // final path statistics. Let the existing event stream finish naturally.
    let clipboard = services.clipboard.member_connected(connection.remote_id());
    tokio::join!(
        business,
        learning,
        clipboard,
        relay_paths,
        datagrams,
        vn_control
    );
}

pub(crate) async fn read_member_datagrams(
    connection: &MemberConnection,
    desktop_input: &broadcast::Sender<Bytes>,
    desktop_stream: impl Fn(Bytes),
    virtual_network: impl Fn(Bytes),
) {
    let mut batch = std::array::from_fn::<_, 32, _>(|_| Bytes::new());
    while let Ok(count) = connection
        .connection()
        .read_many_datagrams(&mut batch)
        .await
    {
        for slot in &mut batch[..count] {
            let packet = std::mem::take(slot);
            if packet.starts_with(&DESKTOP_INPUT_DATAGRAM) {
                let _ = desktop_input.send(packet);
            } else if packet.starts_with(&DESKTOP_STREAM_DATAGRAM) {
                desktop_stream(packet);
            } else if packet.starts_with(&VIRTUAL_NETWORK_DATAGRAM) {
                virtual_network(packet);
            }
        }
        // Even a short batch can be refilled continuously by another worker.
        tokio::task::yield_now().await;
    }
}

enum MemberWork {
    Maintenance(MemberStream),
    Relay(MemberStream),
    Ping(MemberStream),
    Throughput(MemberStream),
    Service(MemberService, ServiceTransport),
}

// Pair before consuming a long-lived handler. Both halves share the same
// bounded opening stage, regardless of which half reaches us first.
async fn classify_incoming(
    incoming: iroh::endpoint::IncomingMemberStream,
    connection: &MemberConnection,
    lease: &DatagramLease,
    pairs: &Pairings,
    #[cfg(feature = "nat-lab-test-hooks")] fault: &crate::channel_stream::PairingFault,
) -> Option<MemberWork> {
    let stream = incoming.accept_unclassified().await.ok()?;
    if stream.is_relay() {
        return Some(MemberWork::Relay(stream));
    }
    if stream.is_maintenance() {
        return Some(MemberWork::Maintenance(stream));
    }
    let (service, stream) = MemberService::classify(stream).await.ok()?;
    let transport = match service {
        MemberService::Ping => return Some(MemberWork::Ping(stream)),
        MemberService::LinkThroughput => return Some(MemberWork::Throughput(stream)),
        service if service.paired() => {
            let (handle, channel) = pairs
                .match_stream(
                    service,
                    stream,
                    #[cfg(feature = "nat-lab-test-hooks")]
                    fault,
                )
                .await
                .ok()??;
            ServiceTransport::paired(connection, handle, Some(channel))
        }
        _ => ServiceTransport::member(connection, stream, lease.clone()),
    };
    Some(MemberWork::Service(service, transport))
}

async fn serve_incoming<F: Future<Output = ()> + Send + 'static>(
    connection: &MemberConnection,
    lease: &DatagramLease,
    #[cfg(feature = "nat-lab-test-hooks")] fault: &crate::channel_stream::PairingFault,
    dispatch: impl Fn(MemberWork) -> F,
) {
    const MAX_MAINTENANCE: usize = 2;
    let pairs = Pairings::new(connection);
    let mut opening = futures_util::stream::FuturesUnordered::new();
    let mut handlers = JoinSet::new();
    let mut ingress = MemberIngress::default();
    let mut maintenance = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = connection.closed() => break,
            _ = maintenance.join_next(), if !maintenance.is_empty() => {}
            _ = handlers.join_next(), if !handlers.is_empty() => {
                if let Some(work) = ingress.handler_finished() {
                    handlers.spawn(dispatch(work));
                }
            }
            result = opening.next(), if !opening.is_empty() => {
                let Some(Ok(Some(work))) = result else { continue };
                if matches!(work, MemberWork::Maintenance(_)) {
                    if maintenance.len() < MAX_MAINTENANCE {
                        maintenance.spawn(dispatch(work));
                    }
                } else if let Ok(Some(work)) = ingress.classified(work, handlers.len()) {
                    handlers.spawn(dispatch(work));
                }
            }
            result = connection.incoming_bi(), if ingress.can_open(opening.len()) => {
                let Ok(incoming) = result else { break };
                opening.push(tokio::time::timeout(
                    Duration::from_secs(60),
                    classify_incoming(
                        incoming, connection, lease, &pairs,
                        #[cfg(feature = "nat-lab-test-hooks")]
                        fault,
                    ),
                ));
            }
        }
    }
}

impl MemberServices {
    async fn dispatch(
        &self,
        connection: &MemberConnection,
        work: MemberWork,
        desktop_datagrams: &broadcast::Sender<Bytes>,
    ) {
        use crate::shared_member_relay::{ATTACH, FIND, OFFER, RELEASE_IDLE, read_operation};

        match work {
            MemberWork::Maintenance(stream) => {
                self.virtual_network
                    .consume_maintenance(connection, stream)
                    .await;
            }
            MemberWork::Relay(mut stream) => {
                let relay = &self.member_relay;
                match read_operation(&mut stream).await {
                    Ok(FIND) => {
                        let _ = relay.find(connection, stream).await;
                    }
                    Ok(ATTACH) => {
                        let _ = relay.transport.attach(connection, stream).await;
                    }
                    Ok(RELEASE_IDLE) => {
                        let _ = relay.transport.release_idle(connection, stream).await;
                    }
                    Ok(OFFER) if !connection.has_qualified_direct() => {
                        if let Ok(address) = relay.transport.receive_offer(connection, stream).await
                        {
                            connection.learn_member_relay_candidate(address);
                        }
                    }
                    _ => {}
                }
            }
            MemberWork::Ping(stream) => {
                let _ = crate::member_service::serve_ping(stream, Duration::from_secs(5)).await;
            }
            MemberWork::Throughput(stream) => {
                self.link_probes
                    .serve(connection, &self.resources, stream)
                    .await;
            }
            MemberWork::Service(service, stream) => match service {
                MemberService::FileChannel => self.files.receive(stream),
                MemberService::Files => {} // Members must use paired file streams.
                MemberService::Terminal | MemberService::TerminalChannel => {
                    let _ = self.terminal.receive(stream).await;
                }
                MemberService::TcpForward | MemberService::TcpChannel => {
                    let _ = self
                        .forwarding
                        .receive(stream, crate::forwarding::Protocol::Tcp)
                        .await;
                }
                MemberService::UdpForward => {
                    let _ = self
                        .forwarding
                        .receive(stream, crate::forwarding::Protocol::Udp)
                        .await;
                }
                MemberService::Web => {
                    let _ = self.web.receive(stream).await;
                }
                MemberService::Clipboard => {
                    let _ = self.clipboard.receive(stream).await;
                }
                MemberService::ClipboardFileChannel => {
                    self.clipboard.receive_file_channel(stream);
                }
                MemberService::NotificationsChannel => {
                    self.notifications.receive(stream).await;
                }
                MemberService::DesktopInput => {
                    let _ = self.desktop_input.receive(stream, desktop_datagrams).await;
                }
                MemberService::DesktopStream => {
                    self.desktop_stream.receive(stream, &self.resources).await
                }
                MemberService::DesktopStreamMedia => {
                    self.desktop_stream.receive_media(stream).await
                }
                MemberService::DesktopStreamAudio => {
                    self.desktop_stream.receive_audio(stream).await
                }
                MemberService::LinkThroughputChannel => {
                    self.link_probes.serve_channel(stream).await
                }
                MemberService::Ping | MemberService::LinkThroughput => {
                    unreachable!("handled before service stream dispatch")
                }
            },
        }
    }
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
    fn session_end(&self) -> Option<FlowEnd> {
        match self {
            Self::Legacy(connection) => connection
                .close_reason()
                .as_ref()
                .map(classify_connection_error),
            Self::Member(stream) => transport_flow::member_end(&stream.connection),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use iroh::{
        Endpoint, RelayMode, SecretKey, TransportAddr,
        endpoint::{
            ControlConfirmation, ControlConnection, MemberFusionAdmission, MemberFusionEndpoint,
            presets,
        },
    };
    use tokio::{sync::mpsc, time::timeout};

    const IO: Duration = Duration::from_secs(5);

    #[derive(Debug)]
    struct Peer(EndpointId);

    impl MemberFusionAdmission for Peer {
        async fn authorize(
            &self,
            connection: &ControlConnection,
        ) -> io::Result<ControlConfirmation> {
            if !self.is_current(connection) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(ControlConfirmation::with_control(|_| {
                Box::pin(async { Ok(()) })
            }))
        }

        fn is_current(&self, connection: &ControlConnection) -> bool {
            connection.remote_id() == self.0
        }

        fn permits_data_path(&self, path: &TransportAddr) -> bool {
            path.is_ip()
        }
    }

    pub(crate) async fn member_pair() -> (
        MemberFusionEndpoint,
        MemberFusionEndpoint,
        MemberConnection,
        MemberConnection,
    ) {
        let keys = [SecretKey::generate(), SecretKey::generate()];
        let mut endpoints = Vec::new();
        for side in 0..2 {
            endpoints.push(
                Endpoint::builder(presets::Minimal)
                    .clear_ip_transports()
                    .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
                    .unwrap()
                    .secret_key(keys[side].clone())
                    .relay_mode(RelayMode::Disabled)
                    .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                    .member_fusion(
                        crate::member_service::FUSED_MEMBER_ALPN,
                        Peer(keys[1 - side].public()),
                    )
                    .admission_timeout(IO)
                    .bind(Duration::from_secs(45))
                    .await
                    .unwrap(),
            );
        }
        let server = endpoints.pop().unwrap();
        let client = endpoints.pop().unwrap();
        // Exercise the upstream prefix queues on one side and direct
        // acceptance on the other, as in a mixed member session.
        server
            .set_repair_exchange(|_, _, _, _, _| async { Err(io::ErrorKind::Unsupported.into()) });
        let (outgoing, incoming) = timeout(IO, async {
            tokio::join!(
                client.connect(EndpointAddr::new(server.id()).with_addrs(server.addr().addrs)),
                server.accept()
            )
        })
        .await
        .unwrap();
        (
            client,
            server,
            outgoing.unwrap(),
            incoming.unwrap().unwrap(),
        )
    }

    #[tokio::test]
    async fn buffered_datagrams_yield_after_one_batch_and_drain_on_close() {
        let (_client, _server, tx, rx) = member_pair().await;
        let (input, _) = broadcast::channel(1);
        let before = rx.stats().frame_rx.datagram;
        for _ in 0..65 {
            tx.connection()
                .send_datagram(Bytes::from_static(b"VN-data"))
                .unwrap();
        }
        timeout(IO, async {
            while rx.stats().frame_rx.datagram < before + 65 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        rx.connection().close(0u32.into(), b"drain buffered frames");
        let received = Cell::new(0);
        let reader = read_member_datagrams(
            &rx,
            &input,
            |_| panic!("unexpected desktop frame"),
            |bytes| {
                assert_eq!(bytes.as_ref(), b"VN-data");
                received.set(received.get() + 1);
            },
        );
        tokio::pin!(reader);
        assert!(futures_util::poll!(&mut reader).is_pending());
        assert_eq!(received.get(), 32);
        timeout(IO, reader).await.unwrap();
        assert_eq!(received.get(), 65);
    }

    pub(crate) async fn ping_server(connection: &MemberConnection) {
        serve_incoming(
            connection,
            &DatagramLease::default(),
            #[cfg(feature = "nat-lab-test-hooks")]
            &Default::default(),
            |work| async move {
                let MemberWork::Ping(stream) = work else {
                    panic!("expected ping")
                };
                crate::member_service::serve_ping(stream, IO).await.unwrap();
            },
        )
        .await;
    }

    #[tokio::test]
    async fn expired_waiter_never_dials_or_blocks_another_peer() {
        let queue = PeerDials::default();
        let peer = SecretKey::generate().public();
        let other = SecretKey::generate().public();
        let holder = queue.dial(peer);
        let guard = holder.mutex.as_ref().unwrap().lock().await;
        let calls = Cell::new(0);
        let contact = || {
            calls.set(calls.get() + 1);
            std::future::ready(())
        };
        let deadline = Instant::now() + Duration::from_millis(30);
        let mut waiting = Box::pin(queue.acquire(peer, deadline, contact));
        assert!(futures_util::poll!(&mut waiting).is_pending());
        queue
            .acquire(other, Instant::now() + IO, contact)
            .await
            .unwrap();
        assert_eq!(calls.get(), 1);
        assert!(waiting.await.is_err());
        drop(guard);
        drop(holder);
        // Even a ready lock must not start a dial past the submission clock.
        assert!(queue.acquire(peer, deadline, contact).await.is_err());
        assert_eq!(calls.get(), 1);
        queue
            .acquire(peer, Instant::now() + IO, contact)
            .await
            .unwrap();
        assert_eq!(calls.get(), 2);
        assert!(queue.dials.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn unsupported_member_clipboard_does_not_redial_a_scoped_guest_alpn() {
        use crate::admission_proof::{AdmissionScope, AdmissionSecret};
        let local = SecretKey::generate().public();
        let peer = SecretKey::generate().public();
        let gate = crate::admission_gate::AdmissionGate::new(
            local,
            AdmissionScope::new([1; 32], 1),
            Some(AdmissionSecret::generate()),
        );
        let clipboard = crate::clipboard::CLIPBOARD_ALPNS[0];
        gate.update_authorization([*local.as_bytes(), *peer.as_bytes()], []);
        gate.update_service_policy(
            clipboard,
            vec![(*peer.as_bytes(), u64::MAX)],
            Default::default(),
        );
        let attempts = Cell::new(0);
        let dial = || {
            dial_scoped_service(
                &gate,
                EndpointAddr::new(peer),
                MemberService::Clipboard,
                |_| async { Err(io::Error::from(io::ErrorKind::Unsupported).into()) },
                |_, alpn| {
                    attempts.set(attempts.get() + 1);
                    std::future::ready(Ok(alpn))
                },
            )
        };
        let error = dial().await.unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(attempts.get(), 0);
        gate.update_authorization([*local.as_bytes()], []);
        assert_eq!(dial().await.unwrap(), clipboard);
        assert_eq!(attempts.get(), 1);
    }

    #[tokio::test]
    async fn maintenance_and_pairing_progress_with_ordinary_admission_saturated() {
        let (client, server, tx, rx) = member_pair().await;
        let (started, mut ready) = mpsc::unbounded_channel();
        let lease = DatagramLease::default();
        #[cfg(feature = "nat-lab-test-hooks")]
        let fault = Default::default();
        let serve = serve_incoming(
            &rx,
            &lease,
            #[cfg(feature = "nat-lab-test-hooks")]
            &fault,
            |work| {
                let started = started.clone();
                async move {
                    match work {
                        MemberWork::Service(service, transport) => {
                            // Two handlers outlive the stream; the other 98
                            // retain both halves while maintenance arrives.
                            let held = (!matches!(
                                service,
                                MemberService::Web | MemberService::TcpChannel
                            ))
                            .then_some(transport);
                            started.send(service).unwrap();
                            std::future::pending::<()>().await;
                            drop(held);
                        }
                        MemberWork::Maintenance(mut stream) => {
                            let (send, recv) = stream.streams();
                            assert_eq!(recv.read_to_end(8).await.unwrap(), b"lease");
                            send.write_all(b"ok").await.unwrap();
                            send.finish().unwrap();
                        }
                        _ => panic!("unexpected member work"),
                    }
                }
            },
        );
        let exercise = async {
            let web = MemberService::Web.open(&tx).await.unwrap();
            assert_eq!(ready.recv().await.unwrap(), MemberService::Web);
            drop(web);
            let mut held = Vec::new();
            for service in [
                MemberService::DesktopStream,
                MemberService::DesktopStreamAudio,
                MemberService::DesktopStreamMedia,
            ]
            .into_iter()
            .chain(std::iter::repeat_n(MemberService::TcpForward, 95))
            {
                held.push(service.open(&tx).await.unwrap());
                assert_eq!(ready.recv().await.unwrap(), service);
            }
            let mut data = tx.open_paired_data(0).await.unwrap();
            let mut header = [0; 26];
            header[0] = MemberService::TcpChannel as u8;
            data.streams().0.write_all(&header).await.unwrap();
            assert!(
                timeout(Duration::from_millis(50), tx.open_bi())
                    .await
                    .is_err()
            );
            let mut renewal = tx.open_maintenance_bi().await.unwrap();
            let mut control = tx.open_business_control().await.unwrap();
            control.streams().0.write_all(&header).await.unwrap();
            assert_eq!(ready.recv().await.unwrap(), MemberService::TcpChannel);
            drop((control, data));
            for turn in 0..3 {
                if turn == 1 {
                    // One more classified business is now waiting for a handler.
                    held.push(MemberService::TcpForward.open(&tx).await.unwrap());
                }
                if turn != 0 {
                    renewal = tx.open_maintenance_bi().await.unwrap();
                }
                let (send, recv) = renewal.streams();
                send.write_all(b"lease").await.unwrap();
                send.finish().unwrap();
                assert_eq!(recv.read_to_end(8).await.unwrap(), b"ok");
                assert!(ready.try_recv().is_err());
            }
            assert_eq!(
                client.selected_connection(server.id()).unwrap().stable_id(),
                tx.stable_id()
            );
        };
        tokio::select! {
            _ = serve => panic!("ingress retired before renewal"),
            result = timeout(IO, exercise) => result.unwrap(),
        }
        tokio::join!(client.close(), server.close());
    }
}

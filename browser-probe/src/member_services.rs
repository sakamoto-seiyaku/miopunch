//! Business streams owned separately from the browser's selected member session.
use super::*;
use crate::{
    business_channel::{BusinessChannel, ChannelClass, ChannelContext, ChannelFailure},
    channel_stream::{BoundChannel, ChannelHandle, Pairings, open_scoped_terminal},
    connection_coordinator::{AttemptContext, ConnectError, ContactDialFailure as Failure},
    data_stream::DataStream,
    forwarding::ChannelRequest,
    notifications::{Link, Subscription},
};
use iroh::endpoint::{MemberConnection, MemberStream, MemberStreamLease, StreamControl};
use miocube_core::notifications::{NotificationScope, NotificationsOpen};
use miocube_core::transport_flow::{self, FlowEnd, classify_connection_error};
use n0_future::time::Instant;
use std::{cell::RefCell, collections::BTreeMap, io, rc::Rc};
use tokio_util::sync::CancellationToken;

pub(super) use crate::member_service::FUSED_MEMBER_ALPN;
use crate::member_service::MemberService;

#[path = "desktop_stream.rs"]
mod desktop_stream;

#[derive(Clone, Debug)]
pub(super) enum ServiceConnection {
    Legacy(Connection),
    Member(Arc<MemberFlow>),
}
#[derive(Debug)]
pub(super) struct MemberFlow {
    member: MemberConnection,
    kind: FlowKind,
}

#[derive(Debug)]
enum FlowKind {
    Single {
        halves: Mutex<Option<(iroh::endpoint::SendStream, iroh::endpoint::RecvStream)>>,
        control: StreamControl,
        stream: u64,
        _lease: MemberStreamLease,
    },
    Paired(ChannelHandle),
}

impl MemberFlow {
    fn take_single(&self) -> io::Result<(iroh::endpoint::SendStream, iroh::endpoint::RecvStream)> {
        let FlowKind::Single { halves, .. } = &self.kind else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        halves
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| io::Error::other("service stream already opened"))
    }

    fn abort(&self, code: iroh::endpoint::VarInt) {
        match &self.kind {
            FlowKind::Single { control, .. } => control.abort(code),
            FlowKind::Paired(handle) => handle.abort(code),
        }
    }

    fn peer_stop(&self) -> Option<u64> {
        match &self.kind {
            FlowKind::Single { control, .. } => transport_flow::peer_stop(control, None),
            FlowKind::Paired(handle) => handle.peer_stop(),
        }
    }
}

impl From<Connection> for ServiceConnection {
    fn from(connection: Connection) -> Self {
        Self::Legacy(connection)
    }
}

pub(super) enum ServiceScope {
    Stream {
        flow: std::sync::Weak<MemberFlow>,
        alpn: Vec<u8>,
    },
    // Track the entire subscription, including dials and gaps between pairs.
    Notifications {
        scope: NotificationScope,
        cancel: CancellationToken,
    },
}
impl ServiceScope {
    pub(super) fn is_live(&self) -> bool {
        match self {
            Self::Stream { flow, .. } => flow.strong_count() != 0,
            Self::Notifications { cancel, .. } => !cancel.is_cancelled(),
        }
    }
    pub(super) fn refresh(&self, saved: &SavedNode, network_changed: bool) -> bool {
        let (flow, alpn) = match self {
            Self::Notifications { scope, cancel } => {
                if network_changed
                    || saved.guest.is_some()
                    || saved.stage() != "Complete"
                    || saved
                        .service_access()
                        .ok()
                        .and_then(|access| access.notification_access(*scope, true))
                        .is_none()
                {
                    cancel.cancel();
                }
                return !cancel.is_cancelled();
            }
            Self::Stream { flow, alpn } => (flow, alpn.as_slice()),
        };
        let Some(flow) = flow.upgrade() else {
            return false;
        };
        if network_changed || !BrowserGate::permits(saved, flow.member.remote_id(), alpn) {
            flow.abort(
                if alpn == crate::file_transfer::FILE_ALPN {
                    let code = crate::file_transfer::stop_code(
                        crate::file_transfer::FileError::AccessRevoked,
                    );
                    if matches!(flow.kind, FlowKind::Paired(_)) {
                        crate::file_transfer::channel::member_stop_code(code)
                    } else {
                        code
                    }
                } else {
                    1u32
                }
                .into(),
            );
            return false;
        }
        true
    }
}

impl ServiceConnection {
    pub(super) fn member(member: MemberConnection, stream: MemberStream) -> Self {
        let control = stream.control();
        let (send, recv, lease) = stream.into_parts();
        Self::Member(Arc::new(MemberFlow {
            member,
            kind: FlowKind::Single {
                stream: send.id().into(),
                halves: Mutex::new(Some((send, recv))),
                control,
                _lease: lease,
            },
        }))
    }

    fn paired(member: MemberConnection, handle: ChannelHandle) -> Self {
        Self::Member(Arc::new(MemberFlow {
            member,
            kind: FlowKind::Paired(handle),
        }))
    }

    fn metadata(&self) -> &Connection {
        match self {
            Self::Legacy(connection) => connection,
            Self::Member(flow) => flow.member.connection(),
        }
    }

    pub(super) fn track(&self, gate: &BrowserGate, alpn: &[u8]) -> Result<(), JsValue> {
        let Self::Member(flow) = self else {
            return Ok(());
        };
        gate.track_service(ServiceScope::Stream {
            flow: Arc::downgrade(flow),
            alpn: alpn.to_vec(),
        })
    }

    pub(super) fn same_flow(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Legacy(a), Self::Legacy(b)) => a.stable_id() == b.stable_id(),
            (Self::Member(a), Self::Member(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
    pub(super) fn is_member(&self) -> bool {
        matches!(self, Self::Member(_))
    }
    pub(super) fn legacy(&self) -> Option<&Connection> {
        match self {
            Self::Legacy(connection) => Some(connection),
            Self::Member(_) => None,
        }
    }

    pub(super) async fn stream(&self, outgoing: bool) -> io::Result<DataStream> {
        match self {
            Self::Legacy(connection) if outgoing => DataStream::open(connection).await,
            Self::Legacy(connection) => DataStream::accept(connection).await,
            Self::Member(flow) => {
                let (send, recv) = flow.take_single()?;
                Ok(DataStream::from_parts(send, recv))
            }
        }
    }
    pub(super) fn close(&self, code: iroh::endpoint::VarInt, reason: &[u8]) {
        match self {
            Self::Legacy(connection) => {
                let (code, reason) = crate::file_transfer::legacy_stop(code.into_inner(), reason);
                connection.close(code, reason);
            }
            Self::Member(flow) if code != 0u32.into() => flow.abort(code),
            Self::Member(_) => {}
        }
    }
    pub(super) async fn closed(&self) -> FlowEnd {
        match self {
            Self::Legacy(connection) => classify_connection_error(&connection.closed().await),
            Self::Member(flow) => match &flow.kind {
                FlowKind::Single { control, .. } => {
                    transport_flow::observe_end(&flow.member, control, None).await
                }
                FlowKind::Paired(handle) => handle.end().await,
            },
        }
    }
    pub(crate) fn peer_error(&self) -> Option<crate::file_transfer::FileError> {
        match self {
            Self::Legacy(connection) => crate::file_transfer::peer_error(connection),
            Self::Member(flow) => flow.peer_stop().and_then(crate::file_transfer::stop_error),
        }
    }
    pub(super) fn status(&self) -> serde_json::Value {
        let mut status = crate::file_transfer::path_status(self.metadata());
        if let Self::Member(flow) = self {
            match &flow.kind {
                FlowKind::Single { stream, .. } => status["stream"] = serde_json::json!(stream),
                FlowKind::Paired(handle) => {
                    status["stream"] = serde_json::json!(u64::from(handle.data_id()));
                    status["control_stream"] = serde_json::json!(handle.control_id());
                }
            }
        }
        status
    }
}
impl crate::business_channel::ChannelTransport for ServiceConnection {
    fn session_end(&self) -> Option<FlowEnd> {
        match self {
            Self::Legacy(connection) => connection
                .close_reason()
                .as_ref()
                .map(classify_connection_error),
            Self::Member(flow) => transport_flow::member_end(&flow.member),
        }
    }
}

impl crate::file_transfer::FileTransport for ServiceConnection {
    fn status(&self) -> serde_json::Value {
        self.status()
    }
    fn abort(&self, code: u32, reason: &[u8]) {
        self.close(code.into(), reason);
    }
    fn peer_error(&self) -> Option<crate::file_transfer::FileError> {
        self.peer_error()
    }
    fn peer_stop(&self) -> Option<u64> {
        let Self::Member(flow) = self else {
            return None;
        };
        flow.peer_stop()
    }
    async fn closed(&self) {
        self.closed().await;
    }
}

// Admission checks use the original session's authenticated metadata. A business
// operation's close still acts only on its stream.
impl AuthenticatedControl for ServiceConnection {
    fn remote_id(&self) -> iroh_base::EndpointId {
        self.metadata().remote_id()
    }
    fn stable_id(&self) -> usize {
        self.metadata().stable_id()
    }
    fn side(&self) -> iroh::endpoint::Side {
        self.metadata().side()
    }
    fn alpn(&self) -> &[u8] {
        self.metadata().alpn()
    }
    fn caller_deadline(&self) -> Option<n0_future::time::Instant> {
        self.metadata().caller_deadline()
    }
    fn attempt_cancellation(&self) -> Option<tokio_util::sync::CancellationToken> {
        self.metadata().attempt_cancellation()
    }
    fn close_reason(&self) -> Option<iroh::endpoint::ConnectionError> {
        self.metadata().close_reason()
    }
    fn close(&self, code: iroh::endpoint::VarInt, reason: &[u8]) {
        Self::close(self, code, reason);
    }
    fn paths(&self) -> iroh::endpoint::PathList<'_> {
        self.metadata().paths()
    }
    fn revocation_handle(&self) -> iroh::endpoint::WeakControlConnection {
        self.metadata().weak_handle().into()
    }
    fn export_keying_material(
        &self,
        output: &mut [u8],
        label: &[u8],
        context: &[u8],
    ) -> Result<(), iroh::endpoint::ExportKeyingMaterialError> {
        self.metadata()
            .export_keying_material(output, label, context)
    }
    async fn open_control_exchange(&self) -> io::Result<ControlExchange> {
        Err(io::ErrorKind::Unsupported.into())
    }
    async fn accept_control_exchange(&self) -> io::Result<ControlExchange> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

fn member_failure(error: io::Error) -> Failure {
    if transport_flow::classify_error(&error) == FlowEnd::AdmissionDenied {
        return Failure::Terminal(ConnectError::IdentityOrAdmissionRejected);
    }
    match error.kind() {
        io::ErrorKind::PermissionDenied => {
            Failure::Terminal(ConnectError::IdentityOrAdmissionRejected)
        }
        io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => {
            Failure::Terminal(ConnectError::InvalidControl)
        }
        io::ErrorKind::Unsupported => Failure::Terminal(ConnectError::ProtocolUnsupported),
        _ => Failure::Unavailable(ConnectError::DataPathUnavailable),
    }
}

enum ServiceContact {
    Legacy(Connection),
    Member(MemberConnection),
}

// Fusion already joins member waiters and owns their shared dial. Only
// dedicated guest connections need a queue, shared by all services on a node.
#[derive(Default)]
pub(super) struct ServiceDials {
    guests: RefCell<BTreeMap<iroh::EndpointId, Rc<tokio::sync::Mutex<()>>>>,
    #[cfg(feature = "miocube-test-hooks")]
    pub(super) hold_web: std::cell::Cell<Option<iroh::EndpointId>>,
}

struct GuestDial<'a> {
    dials: &'a ServiceDials,
    peer: iroh::EndpointId,
    queue: Rc<tokio::sync::Mutex<()>>,
}

impl Drop for GuestDial<'_> {
    fn drop(&mut self) {
        // The registry and this last caller are the only remaining owners.
        // The borrowed lock (or pending lock future) drops before this ticket.
        if Rc::strong_count(&self.queue) == 2 {
            self.dials.guests.borrow_mut().remove(&self.peer);
        }
    }
}

impl ServiceDials {
    fn guest(&self, peer: iroh::EndpointId) -> GuestDial<'_> {
        GuestDial {
            dials: self,
            peer,
            queue: self.guests.borrow_mut().entry(peer).or_default().clone(),
        }
    }

    async fn setup<T>(
        &self,
        guest: Option<iroh::EndpointId>,
        attempt: &AttemptContext,
        work: impl AsyncFnOnce(AttemptContext) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let check_deadline = || {
            if Instant::now() >= attempt.deadline {
                Err(Failure::Unavailable(ConnectError::DeadlineExceeded))
            } else {
                Ok(())
            }
        };
        let setup = async {
            check_deadline()?;
            let ticket = guest.map(|peer| self.guest(peer));
            let _guard = if let Some(ticket) = &ticket {
                let guard = ticket.queue.lock().await;
                check_deadline()?;
                Some(guard)
            } else {
                None
            };
            let opened = work(attempt.clone()).await?;
            // A resumed browser task can beat its overdue timer callback.
            check_deadline()?;
            Ok(opened)
        };
        tokio::select! {
            biased;
            _ = attempt.cancellation.cancelled() => Err(Failure::Terminal(ConnectError::Cancelled)),
            _ = n0_future::time::sleep_until(attempt.deadline) => Err(Failure::Unavailable(ConnectError::DeadlineExceeded)),
            result = setup => result,
        }
    }
}

fn guest_scope(saved: &SavedNode, peer: iroh::EndpointId, alpn: &[u8]) -> Result<bool, Failure> {
    if !BrowserGate::permits(saved, peer, alpn) {
        return Err(Failure::Terminal(ConnectError::IdentityOrAdmissionRejected));
    }
    Ok(saved.guest.is_some() || saved.guest_pair(peer, alpn))
}

#[derive(Clone)]
pub(super) struct ServiceDialer {
    member: iroh::endpoint::MemberFusionEndpoint,
    coordinator: crate::connection_coordinator::ConnectionCoordinator,
    gate: BrowserGate,
    relay: crate::shared_member_relay::MemberRelay,
    dials: Rc<ServiceDials>,
    budget: Duration,
}
impl ServiceDialer {
    // Capture before spawning a request owner, not when it first gets polled.
    pub(super) fn submit(&self, cancel: &CancellationToken) -> AttemptContext {
        AttemptContext::new(Instant::now() + self.budget, cancel.clone())
    }

    pub(super) async fn acquire_member(
        &self,
        address: EndpointAddr,
        alpn: &[u8],
    ) -> Result<MemberConnection, Failure> {
        use futures_util::StreamExt;
        let candidates = futures_util::stream::iter(self.relay.candidates(address.id)).flatten();
        let member = self
            .member
            .connect_with_relay_candidates(address.clone(), candidates)
            .await
            .map_err(member_failure)?;
        let saved = self
            .gate
            .installed()
            .await
            .map_err(|_| Failure::Terminal(ConnectError::IdentityOrAdmissionRejected))?;
        if guest_scope(&saved, address.id, alpn)? {
            return Err(Failure::Terminal(ConnectError::IdentityOrAdmissionRejected));
        }
        Ok(member)
    }

    async fn open_with<T>(
        &self,
        address: EndpointAddr,
        alpn: &[u8],
        attempt: AttemptContext,
        open: impl AsyncFnOnce(ServiceContact) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let denied = |_| Failure::Terminal(ConnectError::IdentityOrAdmissionRejected);
        let peer = address.id;
        let guest = {
            let saved = self.gate.service_snapshot().map_err(denied)?;
            saved.guest.is_some() || saved.guest_pair(peer, alpn)
        };
        self.dials
            .setup(guest.then_some(peer), &attempt, async |attempt| {
                // The snapshot only selects a queue. Check installed access
                // after waiting and never switch admission scopes mid-dial.
                let saved = self.gate.installed().await.map_err(denied)?;
                if guest_scope(&saved, peer, alpn)? != guest {
                    return Err(Failure::Terminal(ConnectError::IdentityOrAdmissionRejected));
                }
                drop(saved);
                #[cfg(feature = "miocube-test-hooks")]
                if alpn == crate::web::WEB_ALPN && self.dials.hold_web.get() == Some(peer) {
                    self.dials.hold_web.set(None);
                    std::future::pending::<()>().await;
                }
                let contact = if guest {
                    ServiceContact::Legacy(
                        self.coordinator
                            .connect_alpn_classified(address, alpn, attempt)
                            .await?,
                    )
                } else {
                    ServiceContact::Member(self.acquire_member(address, alpn).await?)
                };
                open(contact).await
            })
            .await
    }

    async fn single(
        &self,
        contact: ServiceContact,
        alpn: &[u8],
    ) -> Result<ServiceConnection, Failure> {
        let member = match contact {
            ServiceContact::Legacy(connection) => return Ok(ServiceConnection::Legacy(connection)),
            ServiceContact::Member(member) => member,
        };
        let service = MemberService::from_alpn(alpn)
            .ok_or(Failure::Terminal(ConnectError::ProtocolUnsupported))?;
        let stream = service.open(&member).await.map_err(member_failure)?;
        let transport = ServiceConnection::member(member, stream);
        transport
            .track(&self.gate, alpn)
            .map_err(|_| Failure::Terminal(ConnectError::IdentityOrAdmissionRejected))?;
        Ok(transport)
    }

    pub(super) async fn open_stream(
        &self,
        address: EndpointAddr,
        alpn: &[u8],
        attempt: AttemptContext,
    ) -> Result<(ServiceConnection, DataStream), JsValue> {
        self.open_with(address, alpn, attempt, async |contact| {
            let connection = self.single(contact, alpn).await?;
            let stream = connection.stream(true).await.map_err(member_failure)?;
            Ok((connection, stream))
        })
        .await
        .map_err(|failure| error(failure.error()))
    }

    async fn pair(
        &self,
        member: MemberConnection,
        service: MemberService,
        previous: Option<&ChannelRequest>,
    ) -> Result<
        (ServiceConnection, BoundChannel, ChannelRequest),
        crate::connection_coordinator::ContactDialFailure,
    > {
        let (handle, stream, request) = BoundChannel::open_member(&member, service, previous)
            .await
            .map_err(member_failure)?;
        let transport = ServiceConnection::paired(member, handle);
        transport
            .track(&self.gate, service.legacy_alpn())
            .map_err(|_| Failure::Terminal(ConnectError::IdentityOrAdmissionRejected))?;
        Ok((transport, stream, request))
    }

    pub(super) fn start_notifications(
        &self,
        subscription: Subscription,
        budget: Arc<ChannelContext>,
    ) -> Result<(), JsValue> {
        let Subscription {
            link,
            outgoing,
            watch,
        } = subscription;
        // Register once per opt-in. Unlike the child route token this also
        // observes revocation between a terminal stream and its next dial.
        if let Some(cancel) = watch {
            self.gate.track_service(ServiceScope::Notifications {
                scope: link.scope,
                cancel,
            })?;
        }
        let dialer = self.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let channel = Arc::new(BusinessChannel::new(budget, ChannelClass::Notifications));
            let network = dialer.carry_notifications(&channel, &link);
            tokio::select! {
                biased;
                _ = link.cancel.cancelled() => (),
                _ = channel.run_direct(network) => (),
                _ = link.io(channel.clone(), outgoing) => (),
            }
            link.ended();
        });
        Ok(())
    }

    // Tag 17 has no ALPN dial path. Resolve the current route at each
    // attempt and only ever borrow the admitted, fused member connection.
    async fn notifications_channel(
        &self,
        link: &Link,
        attempt: AttemptContext,
        previous: Option<&ChannelRequest>,
    ) -> Result<(ServiceConnection, BoundChannel, ChannelRequest), Failure> {
        let denied = Failure::Terminal(ConnectError::IdentityOrAdmissionRejected);
        let peer = iroh::EndpointId::from_bytes(link.scope.peer.as_bytes()).map_err(|_| denied)?;
        self.dials
            .setup(None, &attempt, async |_| {
                let denied = || Failure::Terminal(ConnectError::IdentityOrAdmissionRejected);
                let saved = self.gate.installed().await.map_err(|_| denied())?;
                if !link.permitted() || !BrowserGate::permits(&saved, peer, FUSED_MEMBER_ALPN) {
                    return Err(denied());
                }
                let address = if self.relay.enabled() {
                    saved.service_address_for(peer)
                } else {
                    saved.address_for(peer)
                }
                .map_err(|_| denied())?;
                drop(saved);
                let member = self.acquire_member(address, FUSED_MEMBER_ALPN).await?;
                if !link.permitted() {
                    return Err(denied());
                }
                let (handle, stream, request) = BoundChannel::open_member(
                    &member,
                    MemberService::NotificationsChannel,
                    previous,
                )
                .await
                .map_err(member_failure)?;
                Ok((ServiceConnection::paired(member, handle), stream, request))
            })
            .await
    }

    async fn carry_notifications(
        &self,
        channel: &BusinessChannel,
        link: &Link,
    ) -> Result<(), ChannelFailure> {
        let attempt = self.submit(&link.cancel);
        let initial_deadline = attempt.deadline;
        let first = self
            .notifications_channel(link, attempt, None)
            .await
            .map_err(|failure| match failure {
                Failure::Terminal(cause) | Failure::Unavailable(cause) => cause,
            })?;
        channel
            .carry_with_recovery(
                first,
                |stream, request, deadline| async move {
                    if !link.permitted() {
                        return Err("notification access revoked".into());
                    }
                    let generation = request.generation;
                    let open = NotificationsOpen::new(request);
                    let stream = stream
                        .open_notifications(&open, deadline.or(Some(initial_deadline)))
                        .await?;
                    link.ready(generation)?;
                    Ok(stream)
                },
                |at, mut previous| async move {
                    link.interrupted()?;
                    loop {
                        let attempt = AttemptContext::new(at, link.cancel.clone());
                        match self
                            .notifications_channel(link, attempt, Some(&previous))
                            .await
                        {
                            Ok(pair) => return Ok(pair),
                            Err(Failure::Terminal(cause)) => return Err(cause.into()),
                            Err(Failure::Unavailable(ConnectError::DeadlineExceeded)) => {
                                return Err(crate::business_channel::RecoveryExpired.into());
                            }
                            Err(Failure::Unavailable(_)) => {
                                previous = previous.next_attempt()?;
                                let retry = self
                                    .gate
                                    .service_snapshot()
                                    .map_err(|_| "notification policy unavailable")?
                                    .resources
                                    .as_ref()
                                    .map(|r| r.maintenance.path_retry_base_ms)
                                    .unwrap_or_else(|| {
                                        BrowserMaintenancePolicy::default().path_retry_base_ms
                                    });
                                n0_future::time::sleep(Duration::from_millis(retry)).await;
                            }
                        }
                    }
                },
            )
            .await
    }

    pub(super) async fn file_channel(
        &self,
        address: EndpointAddr,
        deadline: n0_future::time::Instant,
        cancel: tokio_util::sync::CancellationToken,
        previous: Option<&ChannelRequest>,
    ) -> Result<
        (ServiceConnection, Option<(BoundChannel, ChannelRequest)>),
        crate::connection_coordinator::ContactDialFailure,
    > {
        self.open_with(
            address,
            crate::file_transfer::FILE_ALPN,
            AttemptContext::new(deadline, cancel),
            async |contact| match contact {
                ServiceContact::Legacy(connection) if previous.is_none() => {
                    Ok((connection.into(), None))
                }
                ServiceContact::Legacy(_) => {
                    Err(Failure::Terminal(ConnectError::IdentityOrAdmissionRejected))
                }
                ServiceContact::Member(member) => {
                    let (transport, stream, request) = self
                        .pair(member, MemberService::FileChannel, previous)
                        .await?;
                    Ok((transport, Some((stream, request))))
                }
            },
        )
        .await
    }

    pub(super) async fn reconnect_file(
        &self,
        address: &EndpointAddr,
        at: n0_future::time::Instant,
        cancel: &tokio_util::sync::CancellationToken,
        previous: &ChannelRequest,
    ) -> Result<
        crate::file_transfer::channel::Carrier<ServiceConnection>,
        crate::business_channel::ChannelFailure,
    > {
        use crate::connection_coordinator::ContactDialFailure;
        let mut previous = previous.clone();
        loop {
            match self
                .file_channel(address.clone(), at, cancel.clone(), Some(&previous))
                .await
            {
                Ok((next, Some((pair, sent)))) => return Ok((next, pair, sent)),
                Ok((_, None)) => {
                    unreachable!("a member channel cannot resume on a guest connection")
                }
                Err(ContactDialFailure::Terminal(ConnectError::IdentityOrAdmissionRejected)) => {
                    return Err(crate::file_transfer::FileError::AccessRevoked.into());
                }
                Err(ContactDialFailure::Terminal(cause)) => return Err(cause.into()),
                Err(ContactDialFailure::Unavailable(ConnectError::DeadlineExceeded)) => {
                    return Err(crate::business_channel::RecoveryExpired.into());
                }
                Err(ContactDialFailure::Unavailable(_)) => {
                    previous = previous.next_attempt()?;
                    let saved = self
                        .gate
                        .service_snapshot()
                        .map_err(|_| "file policy unavailable")?;
                    let retry = saved
                        .resources
                        .as_ref()
                        .map(|r| r.maintenance.path_retry_base_ms)
                        .unwrap_or_else(|| BrowserMaintenancePolicy::default().path_retry_base_ms);
                    n0_future::time::sleep(Duration::from_millis(retry)).await;
                }
            }
        }
    }

    pub(super) async fn terminal_channel(
        &self,
        address: EndpointAddr,
        attempt: AttemptContext,
        previous: Option<&ChannelRequest>,
    ) -> Result<
        (ServiceConnection, BoundChannel, ChannelRequest),
        crate::connection_coordinator::ContactDialFailure,
    > {
        self.open_with(
            address,
            crate::terminal::TERMINAL_ALPN,
            attempt,
            async |contact| match contact {
                ServiceContact::Legacy(connection) => {
                    let (stream, request) = open_scoped_terminal(&connection, previous)
                        .await
                        .map_err(|_| Failure::Unavailable(ConnectError::DataPathUnavailable))?;
                    Ok((ServiceConnection::Legacy(connection), stream, request))
                }
                ServiceContact::Member(member) => {
                    self.pair(member, MemberService::TerminalChannel, previous)
                        .await
                }
            },
        )
        .await
    }

    pub(super) async fn tcp_channel(
        &self,
        address: EndpointAddr,
        deadline: n0_future::time::Instant,
        cancel: tokio_util::sync::CancellationToken,
        previous: Option<&ChannelRequest>,
    ) -> Result<
        (ServiceConnection, Option<(BoundChannel, ChannelRequest)>),
        crate::connection_coordinator::ContactDialFailure,
    > {
        self.open_with(
            address,
            crate::forwarding::TCP_ALPN,
            AttemptContext::new(deadline, cancel),
            async |contact| match contact {
                ServiceContact::Legacy(connection) if previous.is_none() => {
                    Ok((ServiceConnection::Legacy(connection), None))
                }
                ServiceContact::Legacy(_) => {
                    Err(Failure::Terminal(ConnectError::IdentityOrAdmissionRejected))
                }
                ServiceContact::Member(member) => {
                    let (transport, stream, request) = self
                        .pair(member, MemberService::TcpChannel, previous)
                        .await?;
                    Ok((transport, Some((stream, request))))
                }
            },
        )
        .await
    }

    pub(super) async fn reconnect_tcp(
        &self,
        address: &EndpointAddr,
        at: n0_future::time::Instant,
        cancel: &tokio_util::sync::CancellationToken,
        previous: &ChannelRequest,
    ) -> Result<
        (ServiceConnection, BoundChannel, ChannelRequest),
        crate::business_channel::ChannelFailure,
    > {
        use crate::connection_coordinator::ContactDialFailure;
        let mut previous = previous.clone();
        loop {
            match self
                .tcp_channel(address.clone(), at, cancel.clone(), Some(&previous))
                .await
            {
                Ok((next, Some((pair, sent)))) => return Ok((next, pair, sent)),
                Ok((_, None)) => unreachable!("a member channel cannot resume on guest TCP"),
                Err(ContactDialFailure::Terminal(cause)) => return Err(cause.into()),
                Err(ContactDialFailure::Unavailable(ConnectError::DeadlineExceeded)) => {
                    return Err(crate::business_channel::RecoveryExpired.into());
                }
                Err(ContactDialFailure::Unavailable(_)) => {
                    previous = previous.next_attempt()?;
                    let saved = self
                        .gate
                        .service_snapshot()
                        .map_err(|_| "forward policy unavailable")?;
                    let retry = saved
                        .resources
                        .as_ref()
                        .map(|r| r.maintenance.path_retry_base_ms)
                        .unwrap_or_else(|| BrowserMaintenancePolicy::default().path_retry_base_ms);
                    n0_future::time::sleep(Duration::from_millis(retry)).await;
                }
            }
        }
    }
}
#[cfg(test)]
mod dial_tests {
    use super::*;
    use crate::management_action::ManagementAction;
    use futures_util::FutureExt;

    fn attempt() -> AttemptContext {
        AttemptContext::new(
            Instant::now() + Duration::from_secs(30),
            CancellationToken::new(),
        )
    }

    #[test]
    fn queued_cancel_only_removes_that_guest_waiter() {
        let dials = ServiceDials::default();
        let a = SecretKey::from_bytes(&[1; 32]).public();
        let b = SecretKey::from_bytes(&[2; 32]).public();
        let first = attempt();
        let cancelled = attempt();
        let last = attempt();
        let mut stalled = std::pin::pin!(dials.setup(Some(a), &first, async |_| {
            std::future::pending::<Result<(), Failure>>().await
        }));
        assert!(stalled.as_mut().now_or_never().is_none());
        let mut middle = std::pin::pin!(dials.setup(Some(a), &cancelled, async |_| Ok(())));
        let mut waiting =
            std::pin::pin!(dials.setup(Some(a), &last, async |turn| Ok(turn.deadline)));
        assert!(middle.as_mut().now_or_never().is_none());
        assert!(waiting.as_mut().now_or_never().is_none());
        cancelled.cancellation.cancel();
        assert!(matches!(
            middle.now_or_never(),
            Some(Err(Failure::Terminal(ConnectError::Cancelled)))
        ));
        assert!(waiting.as_mut().now_or_never().is_none());
        for other in [Some(b), None] {
            assert!(matches!(
                dials.setup(other, &last, async |_| Ok(())).now_or_never(),
                Some(Ok(()))
            ));
        }
        first.cancellation.cancel();
        assert!(matches!(
            stalled.now_or_never(),
            Some(Err(Failure::Terminal(ConnectError::Cancelled)))
        ));
        // The next contact gets the submission deadline, not a fresh budget.
        assert!(matches!(waiting.now_or_never(), Some(Ok(at)) if at == last.deadline));
        assert!(dials.guests.borrow().is_empty());
    }

    #[test]
    fn expired_submission_never_starts_contact_even_with_a_busy_guest_queue() {
        let dials = ServiceDials::default();
        let peer = SecretKey::from_bytes(&[3; 32]).public();
        let ticket = dials.guest(peer);
        let _busy = ticket.queue.try_lock().unwrap();
        let expired = AttemptContext::new(Instant::now(), CancellationToken::new());
        for target in [Some(peer), None] {
            let result = dials
                .setup::<()>(target, &expired, async |_| panic!("started expired dial"))
                .now_or_never();
            assert!(matches!(
                result,
                Some(Err(Failure::Unavailable(ConnectError::DeadlineExceeded)))
            ));
        }
    }

    #[test]
    fn revoked_web_member_cannot_start_a_previously_permitted_dial() {
        let admin = SigningKey::generate();
        let peer = SigningKey::generate().verifying_key();
        let id = iroh::EndpointId::from_bytes(peer.as_bytes()).unwrap();
        let mut saved = SavedNode::fresh(*admin.as_bytes());
        saved.create().unwrap();
        saved.recovery_exported = true;
        saved.recovery_saved = true;
        let auth = saved.management_view().unwrap().unwrap();
        let add = saved
            .author_action(&auth, &admin, ManagementAction::AddMember(peer))
            .unwrap();
        let saved = saved.merge_records(vec![(add, None)]).unwrap();
        assert!(matches!(
            guest_scope(&saved, id, crate::web::WEB_ALPN),
            Ok(false)
        ));
        let auth = saved.management_view().unwrap().unwrap();
        let remove = saved
            .author_action(&auth, &admin, ManagementAction::RemoveMember(peer))
            .unwrap();
        let revoked = saved.merge_records(vec![(remove, None)]).unwrap();
        assert!(matches!(
            guest_scope(&revoked, id, crate::web::WEB_ALPN),
            Err(Failure::Terminal(ConnectError::IdentityOrAdmissionRejected))
        ));
    }
}

impl BrowserNetwork {
    pub(super) fn service_dialer(&self) -> ServiceDialer {
        ServiceDialer {
            member: self.member.clone(),
            coordinator: self.connection_coordinator(),
            gate: self.gate.clone(),
            relay: self.member_relay.clone(),
            dials: self.web.service_dials.clone(),
            budget: self.caller_budget,
        }
    }
    pub(super) async fn connect_service(
        &self,
        peer: iroh_base::EndpointId,
        alpn: &[u8],
    ) -> Result<ServiceConnection, JsValue> {
        self.check_store().await?;
        let address = self.service_target_address(peer)?;
        let dialer = self.service_dialer();
        let attempt = dialer.submit(&CancellationToken::new());
        dialer
            .open_with(address, alpn, attempt, async |contact| {
                dialer.single(contact, alpn).await
            })
            .await
            .map_err(|failure| error(failure.error()))
    }

    pub(super) fn service_target_address(
        &self,
        peer: iroh::EndpointId,
    ) -> Result<EndpointAddr, JsValue> {
        let saved = self.gate.service_snapshot()?;
        if self.member_relay.enabled() {
            saved.service_address_for(peer)
        } else {
            saved.address_for(peer)
        }
    }
}

#[wasm_bindgen]
impl BrowserNetwork {
    /// Product Ping on the selected, admitted shared member session.
    pub async fn ping(&self, target: String) -> Result<String, JsValue> {
        let queued = n0_future::time::Instant::now();
        let peer = target.parse().map_err(error)?;
        self.check_store().await?;
        let alpn = MemberService::Ping.legacy_alpn();
        let address = self.service_target_address(peer)?;
        let deadline = n0_future::time::Instant::now() + self.caller_budget;
        let saved = self.gate.installed().await.map_err(|_| {
            error(crate::connection_coordinator::ConnectError::IdentityOrAdmissionRejected)
        })?;
        if !BrowserGate::permits(&saved, peer, alpn) {
            return Err(error(
                crate::connection_coordinator::ConnectError::IdentityOrAdmissionRejected,
            ));
        }
        if saved.guest.is_some() || saved.guest_pair(peer, alpn) {
            return Err(error("product Ping requires the shared member session"));
        }
        let dialer = self.service_dialer();
        let remaining = deadline.saturating_duration_since(n0_future::time::Instant::now());
        let member = n0_future::time::timeout(remaining, dialer.acquire_member(address, alpn))
            .await
            .map_err(|_| error(crate::connection_coordinator::ConnectError::DeadlineExceeded))?
            .map_err(|failure| match failure {
                crate::connection_coordinator::ContactDialFailure::Unavailable(cause)
                | crate::connection_coordinator::ContactDialFailure::Terminal(cause) => {
                    error(cause)
                }
            })?;
        let (contact, sent, received) = n0_future::time::timeout(Duration::from_secs(5), async {
            let stream = MemberService::Ping.open(&member).await.map_err(error)?;
            let contact = ServiceConnection::member(member, stream);
            contact.track(&self.gate, alpn)?;
            let ServiceConnection::Member(flow) = &contact else {
                unreachable!("constructed member service contact");
            };
            let (mut send, mut recv) = flow.take_single().map_err(error)?;
            send.write_all(b"PING").await.map_err(error)?;
            send.finish().map_err(error)?;
            let sent = n0_future::time::Instant::now();
            let reply = recv.read_to_end(64).await.map_err(error)?;
            if reply != b"PONG" {
                return Err(error("invalid product Ping reply"));
            }
            Ok::<_, JsValue>((contact, sent, n0_future::time::Instant::now()))
        })
        .await
        .map_err(error)??;
        serde_json::to_string(
            &serde_json::json!({"reply":"PONG", "transport":contact.status(),
            "timing":{"queue_ms":(sent-queued).as_secs_f64()*1000.0,
                "response_ms":(received-sent).as_secs_f64()*1000.0}}),
        )
        .map_err(error)
    }
}

pub(super) fn receive_members(
    incoming: &std::rc::Rc<incoming::IncomingDispatcher>,
    member: &iroh::endpoint::MemberFusionEndpoint,
    gate: &BrowserGate,
    endpoint: &RestrictedEndpoint,
    relay: &crate::shared_member_relay::MemberRelay,
    files: &std::rc::Rc<files::BrowserFiles>,
    clipboard: &std::rc::Rc<clipboard_host::BrowserClipboard>,
    budget: Duration,
) {
    use crate::shared_member_relay::{ATTACH, OFFER, read_operation};
    incoming.install_active(
        FUSED_MEMBER_ALPN,
        32,
        move || budget,
        |accepting, _| async move {
            let _ = accepting.await;
        },
    );
    let member = member.clone();
    let gate = gate.clone();
    let endpoint = endpoint.clone();
    let relay = relay.clone();
    let files = files.clone();
    let clipboard = clipboard.clone();
    wasm_bindgen_futures::spawn_local(async move {
        while let Some(Ok(connection)) = member.accept().await {
            let relay_registration = relay.track(&connection);
            let gate = gate.clone();
            let endpoint = endpoint.clone();
            let relay = relay.clone();
            let files = files.clone();
            let clipboard = clipboard.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let _relay_registration = relay_registration;
                use futures_util::{StreamExt, stream::FuturesUnordered};
                let relay_paths = relay.maintain(
                    &connection,
                    budget,
                    || !has_direct(&connection),
                    |address| validate_relay_path(&endpoint, &gate, &connection, budget, address),
                );
                let business = async {
                    let mut handlers = FuturesUnordered::new();
                    let pairs = Arc::new(Pairings::new(&connection));
                    loop {
                        let incoming = tokio::select! {
                            _ = connection.closed() => break,
                            _ = handlers.next(), if !handlers.is_empty() => continue,
                            incoming = connection.incoming_bi(), if handlers.len() < 100 => {
                                match incoming { Ok(incoming) => incoming, Err(_) => break }
                            }
                        };
                        let connection = connection.clone();
                        let gate = gate.clone();
                        let endpoint = endpoint.clone();
                        let relay = relay.clone();
                        let files = files.clone();
                        let clipboard = clipboard.clone();
                        let pairs = pairs.clone();
                        handlers.push(async move {
                            let opening = n0_future::time::Instant::now();
                            let Ok(Ok(mut stream)) =
                                n0_future::time::timeout(budget, incoming.accept_unclassified())
                                    .await
                            else {
                                return;
                            };
                            if stream.is_relay() {
                                match read_operation(&mut stream).await {
                                    Ok(ATTACH) => {
                                        let _ = relay.attach(&connection, stream).await;
                                    }
                                    Ok(OFFER) if !has_direct(&connection) => {
                                        if let Ok(address) =
                                            relay.receive_offer(&connection, stream).await
                                        {
                                            validate_relay_path(
                                                &endpoint,
                                                &gate,
                                                &connection,
                                                budget,
                                                address,
                                            )
                                            .await;
                                        }
                                    }
                                    _ => {}
                                }
                                return;
                            }
                            let Ok(Ok((service, stream))) = n0_future::time::timeout(
                                budget.saturating_sub(opening.elapsed()),
                                MemberService::classify(stream),
                            )
                            .await
                            else {
                                return;
                            };
                            if matches!(
                                service,
                                MemberService::DesktopStreamMedia
                                    | MemberService::DesktopStreamAudio
                            ) {
                                desktop_stream::receive(&connection, service, stream).await;
                                return;
                            }
                            let allowed = gate
                                .service_snapshot()
                                .ok()
                                .and_then(|saved| saved.service_access().ok())
                                .is_some_and(|access| {
                                    let Ok(peer) =
                                        VerifyingKey::from_bytes(connection.remote_id().as_bytes())
                                    else {
                                        return false;
                                    };
                                    match service {
                                        MemberService::Ping | MemberService::FileChannel => {
                                            access.member(peer)
                                        }
                                        MemberService::Clipboard => {
                                            crate::clipboard::permitted(&access, peer)
                                        }
                                        _ => false,
                                    }
                                });
                            if !allowed {
                                let code = if service == MemberService::FileChannel {
                                    use crate::file_transfer::{self, FileError};
                                    file_transfer::channel::member_stop_code(
                                        file_transfer::stop_code(FileError::Rejected),
                                    )
                                } else {
                                    1
                                };
                                stream.control().abort(code.into());
                                return;
                            }
                            if service == MemberService::Ping {
                                let _ = crate::member_service::serve_ping(
                                    stream,
                                    Duration::from_secs(5),
                                )
                                .await;
                                return;
                            }
                            if service == MemberService::FileChannel {
                                let Ok(Ok(Some((handle, stream)))) = n0_future::time::timeout(
                                    budget.saturating_sub(opening.elapsed()),
                                    pairs.match_stream(service, stream),
                                )
                                .await
                                else {
                                    return;
                                };
                                let transport = ServiceConnection::paired(connection, handle);
                                let origin = stream.carrier_origin();
                                files.receive_member(transport, stream, origin);
                            } else if service == MemberService::Clipboard {
                                let transport = ServiceConnection::member(connection, stream);
                                if transport.track(&gate, service.legacy_alpn()).is_ok() {
                                    let _ = clipboard.run(transport).await;
                                }
                            }
                        });
                    }
                };
                tokio::select! { _ = business => {}, _ = relay_paths => {} }
            });
        }
    });
}

fn has_direct(connection: &iroh::endpoint::MemberConnection) -> bool {
    connection.paths().iter().any(|path| {
        if !path.is_selected() {
            return false;
        }
        #[cfg(feature = "rtc-probe")]
        if matches!(path.remote_addr(), iroh::TransportAddr::Custom(address)
            if address.id() == crate::rtc_transport::TRANSPORT_ID)
        {
            return true;
        }
        path.is_ip()
    })
}

async fn validate_relay_path(
    endpoint: &RestrictedEndpoint,
    gate: &BrowserGate,
    member: &iroh::endpoint::MemberConnection,
    budget: Duration,
    address: iroh_base::CustomAddr,
) {
    use crate::connection_recovery_core::validate_candidates;
    if has_direct(member) || member.side().is_server() {
        return;
    }
    let original = member.connection();
    let control = endpoint.control_handle(original);
    let target =
        EndpointAddr::new(member.remote_id()).with_addrs([iroh::TransportAddr::Custom(address)]);
    let permits = |path: &iroh::TransportAddr| gate.permits_repair_survival(original, path);
    let check = |_: &Connection, _: &ControlHandle| {
        if member.close_reason().is_some() || has_direct(member) {
            Err(io::ErrorKind::Interrupted.into())
        } else {
            Ok(())
        }
    };
    let validate = async {
        let mut path =
            validate_candidates(endpoint, original, &control, target, &permits, &check).await?;
        path.retain_candidate()
    };
    let _ = n0_future::time::timeout(budget, validate).await;
}

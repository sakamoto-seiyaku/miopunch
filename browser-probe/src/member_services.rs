//! Business streams owned separately from the browser's selected member session.
use super::*;
use crate::{
    channel_stream::{ChannelStream, MemberPair, Pairings, open_scoped_terminal},
    data_stream::DataStream,
    forwarding::ChannelRequest,
};
use iroh::endpoint::{MemberConnection, MemberStream, MemberStreamLease, StreamControl};
use miocube_core::transport_flow::{self, FlowEnd, classify_connection_error};
use std::{io, ops::Deref};

pub(super) use crate::member_service::FUSED_MEMBER_ALPN;
use crate::member_service::MemberService;

#[derive(Clone, Debug)]
pub(super) enum ServiceConnection {
    Legacy(Connection),
    Member(Arc<MemberFlow>),
}
#[derive(Debug)]
pub(super) struct MemberFlow {
    member: MemberConnection,
    raw: Connection,
    halves: Mutex<Option<(iroh::endpoint::SendStream, iroh::endpoint::RecvStream)>>,
    control: StreamControl,
    paired: Option<(StreamControl, u64)>,
    stream: u64,
    _lease: MemberStreamLease,
}
impl MemberFlow {
    fn abort(&self, code: iroh::endpoint::VarInt) {
        if let Some((control, _)) = &self.paired {
            control.abort(code);
        }
        self.control.abort(code);
    }
}

impl From<Connection> for ServiceConnection {
    fn from(connection: Connection) -> Self {
        Self::Legacy(connection)
    }
}
impl Deref for ServiceConnection {
    type Target = Connection;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Legacy(connection) => connection,
            Self::Member(flow) => &flow.raw,
        }
    }
}
pub(super) struct ServiceScope {
    flow: std::sync::Weak<MemberFlow>,
    alpn: Vec<u8>,
}
impl ServiceScope {
    pub(super) fn is_live(&self) -> bool {
        self.flow.strong_count() != 0
    }
    pub(super) fn refresh(&self, saved: &SavedNode, network_changed: bool) -> bool {
        let Some(flow) = self.flow.upgrade() else {
            return false;
        };
        if network_changed || !BrowserGate::permits(saved, flow.member.remote_id(), &self.alpn) {
            flow.abort(
                if self.alpn == crate::file_transfer::FILE_ALPN {
                    let code = crate::file_transfer::stop_code(
                        crate::file_transfer::FileError::AccessRevoked,
                    );
                    if flow.paired.is_some() {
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
            raw: member.connection().clone(),
            member,
            stream: send.id().into(),
            halves: Mutex::new(Some((send, recv))),
            control,
            paired: None,
            _lease: lease,
        }))
    }
    fn paired(member: MemberConnection, pair: MemberPair) -> (Self, ChannelStream) {
        let control = pair.data.control();
        let data_stream = pair.data.into_parts();
        let control_handle = pair.control.control();
        let (control_send, control_recv, _) = pair.control.into_parts();
        let connection = Self::Member(Arc::new(MemberFlow {
            raw: member.connection().clone(),
            member,
            stream: data_stream.0.id().into(),
            halves: Mutex::new(None),
            control,
            paired: Some((control_handle, control_send.id().into())),
            _lease: data_stream.2,
        }));
        let stream = ChannelStream::new(
            (data_stream.0, data_stream.1),
            DataStream::from_parts(control_send, control_recv),
            pair.attempt,
        );
        (connection, stream)
    }

    pub(super) fn track(&self, gate: &BrowserGate, alpn: &[u8]) -> Result<(), JsValue> {
        let Self::Member(flow) = self else {
            return Ok(());
        };
        gate.track_service(ServiceScope {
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
                let (send, recv) = flow
                    .halves
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| io::Error::other("service stream already opened"))?;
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
            Self::Member(flow) => {
                transport_flow::observe_end(
                    &flow.member,
                    &flow.control,
                    flow.paired.as_ref().map(|(control, _)| control),
                )
                .await
            }
        }
    }
    pub(crate) fn peer_error(&self) -> Option<crate::file_transfer::FileError> {
        match self {
            Self::Legacy(connection) => crate::file_transfer::peer_error(connection),
            Self::Member(flow) => transport_flow::peer_stop(&flow.control, None)
                .and_then(crate::file_transfer::stop_error),
        }
    }
    pub(super) fn status(&self) -> serde_json::Value {
        let mut status = crate::file_transfer::path_status(self);
        if let Self::Member(flow) = self {
            status["stream"] = serde_json::json!(flow.stream);
            if let Some((_, id)) = &flow.paired {
                status["control_stream"] = serde_json::json!(id);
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
        transport_flow::peer_stop(
            &flow.control,
            flow.paired.as_ref().map(|(control, _)| control),
        )
    }
    async fn closed(&self) {
        self.closed().await;
    }
}

// Admission checks use the original session's authenticated metadata. A business
// operation's close still acts only on its stream.
impl AuthenticatedControl for ServiceConnection {
    fn remote_id(&self) -> iroh_base::EndpointId {
        self.deref().remote_id()
    }
    fn stable_id(&self) -> usize {
        self.deref().stable_id()
    }
    fn side(&self) -> iroh::endpoint::Side {
        self.deref().side()
    }
    fn alpn(&self) -> &[u8] {
        self.deref().alpn()
    }
    fn caller_deadline(&self) -> Option<n0_future::time::Instant> {
        self.deref().caller_deadline()
    }
    fn attempt_cancellation(&self) -> Option<tokio_util::sync::CancellationToken> {
        self.deref().attempt_cancellation()
    }
    fn close_reason(&self) -> Option<iroh::endpoint::ConnectionError> {
        self.deref().close_reason()
    }
    fn close(&self, code: iroh::endpoint::VarInt, reason: &[u8]) {
        Self::close(self, code, reason);
    }
    fn paths(&self) -> iroh::endpoint::PathList<'_> {
        self.deref().paths()
    }
    fn revocation_handle(&self) -> iroh::endpoint::WeakControlConnection {
        self.deref().weak_handle().into()
    }
    fn export_keying_material(
        &self,
        output: &mut [u8],
        label: &[u8],
        context: &[u8],
    ) -> Result<(), iroh::endpoint::ExportKeyingMaterialError> {
        self.deref().export_keying_material(output, label, context)
    }
    async fn open_control_exchange(&self) -> io::Result<ControlExchange> {
        Err(io::ErrorKind::Unsupported.into())
    }
    async fn accept_control_exchange(&self) -> io::Result<ControlExchange> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

fn member_failure(error: io::Error) -> crate::connection_coordinator::ContactDialFailure {
    use crate::connection_coordinator::{ConnectError, ContactDialFailure as Failure};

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

#[derive(Clone)]
pub(super) struct ServiceDialer {
    member: iroh::endpoint::MemberFusionEndpoint,
    coordinator: crate::connection_coordinator::ConnectionCoordinator,
    gate: BrowserGate,
    relay: crate::shared_member_relay::MemberRelay,
}
impl ServiceDialer {
    pub(super) async fn acquire_member(
        &self,
        address: EndpointAddr,
        alpn: &[u8],
    ) -> Result<MemberConnection, crate::connection_coordinator::ContactDialFailure> {
        use crate::connection_coordinator::{ConnectError, ContactDialFailure as Failure};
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
        if !BrowserGate::permits(&saved, address.id, alpn) {
            return Err(Failure::Terminal(ConnectError::IdentityOrAdmissionRejected));
        }
        Ok(member)
    }

    async fn contact(
        &self,
        address: EndpointAddr,
        alpn: &[u8],
        deadline: n0_future::time::Instant,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<ServiceContact, crate::connection_coordinator::ContactDialFailure> {
        use crate::connection_coordinator::{ConnectError, ContactDialFailure as Failure};
        let saved = self
            .gate
            .installed()
            .await
            .map_err(|_| Failure::Terminal(ConnectError::IdentityOrAdmissionRejected))?;
        if !BrowserGate::permits(&saved, address.id, alpn) {
            return Err(Failure::Terminal(ConnectError::IdentityOrAdmissionRejected));
        }
        if saved.guest.is_some() || saved.guest_pair(address.id, alpn) {
            return self
                .coordinator
                .connect_alpn_classified(
                    address,
                    alpn,
                    crate::connection_coordinator::AttemptContext::new(deadline, cancel),
                )
                .await
                .map(ServiceContact::Legacy);
        }
        self.acquire_member(address, alpn)
            .await
            .map(ServiceContact::Member)
    }

    async fn open_with<T>(
        &self,
        address: EndpointAddr,
        alpn: &[u8],
        deadline: n0_future::time::Instant,
        cancel: tokio_util::sync::CancellationToken,
        open: impl AsyncFnOnce(
            ServiceContact,
        ) -> Result<T, crate::connection_coordinator::ContactDialFailure>,
    ) -> Result<T, crate::connection_coordinator::ContactDialFailure> {
        use crate::connection_coordinator::{ConnectError, ContactDialFailure as Failure};
        let work = async {
            let contact = self
                .contact(address, alpn, deadline, cancel.clone())
                .await?;
            open(contact).await
        };
        tokio::select! {
            _ = cancel.cancelled() => Err(Failure::Terminal(ConnectError::Cancelled)),
            result = n0_future::time::timeout(deadline.saturating_duration_since(n0_future::time::Instant::now()), work)
                => result.unwrap_or(Err(Failure::Unavailable(ConnectError::DeadlineExceeded))),
        }
    }

    pub(super) async fn connect_classified(
        &self,
        address: EndpointAddr,
        alpn: &[u8],
        deadline: n0_future::time::Instant,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<ServiceConnection, crate::connection_coordinator::ContactDialFailure> {
        use crate::connection_coordinator::{ConnectError, ContactDialFailure as Failure};
        self.open_with(address, alpn, deadline, cancel, async |contact| {
            let member = match contact {
                ServiceContact::Legacy(connection) => {
                    return Ok(ServiceConnection::Legacy(connection));
                }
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
        })
        .await
    }

    async fn pair(
        &self,
        member: MemberConnection,
        service: MemberService,
        previous: Option<&ChannelRequest>,
    ) -> Result<
        (ServiceConnection, ChannelStream, ChannelRequest),
        crate::connection_coordinator::ContactDialFailure,
    > {
        use crate::connection_coordinator::{ConnectError, ContactDialFailure as Failure};
        let (pair, request) = MemberPair::open(&member, service, previous)
            .await
            .map_err(member_failure)?;
        let (transport, stream) = ServiceConnection::paired(member, pair);
        transport
            .track(&self.gate, service.legacy_alpn())
            .map_err(|_| Failure::Terminal(ConnectError::IdentityOrAdmissionRejected))?;
        Ok((transport, stream, request))
    }

    pub(super) async fn file_channel(
        &self,
        address: EndpointAddr,
        deadline: n0_future::time::Instant,
        cancel: tokio_util::sync::CancellationToken,
        previous: Option<&ChannelRequest>,
    ) -> Result<
        (ServiceConnection, Option<(ChannelStream, ChannelRequest)>),
        crate::connection_coordinator::ContactDialFailure,
    > {
        use crate::connection_coordinator::{ConnectError, ContactDialFailure as Failure};
        self.open_with(
            address,
            crate::file_transfer::FILE_ALPN,
            deadline,
            cancel,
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
        use crate::connection_coordinator::{ConnectError, ContactDialFailure};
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
        deadline: n0_future::time::Instant,
        cancel: tokio_util::sync::CancellationToken,
        previous: Option<&ChannelRequest>,
    ) -> Result<
        (ServiceConnection, ChannelStream, ChannelRequest),
        crate::connection_coordinator::ContactDialFailure,
    > {
        use crate::connection_coordinator::{ConnectError, ContactDialFailure as Failure};
        self.open_with(
            address,
            crate::terminal::TERMINAL_ALPN,
            deadline,
            cancel,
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
        (ServiceConnection, Option<(ChannelStream, ChannelRequest)>),
        crate::connection_coordinator::ContactDialFailure,
    > {
        use crate::connection_coordinator::{ConnectError, ContactDialFailure as Failure};
        self.open_with(
            address,
            crate::forwarding::TCP_ALPN,
            deadline,
            cancel,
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
        (ServiceConnection, ChannelStream, ChannelRequest),
        crate::business_channel::ChannelFailure,
    > {
        use crate::connection_coordinator::{ConnectError, ContactDialFailure};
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

    pub(super) async fn connect(
        &self,
        address: EndpointAddr,
        alpn: &[u8],
        deadline: n0_future::time::Instant,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<ServiceConnection, JsValue> {
        match self
            .connect_classified(address, alpn, deadline, cancel)
            .await
        {
            Ok(connection) => Ok(connection),
            Err(
                crate::connection_coordinator::ContactDialFailure::Unavailable(cause)
                | crate::connection_coordinator::ContactDialFailure::Terminal(cause),
            ) => Err(error(cause)),
        }
    }
}
impl BrowserNetwork {
    pub(super) fn service_dialer(&self) -> ServiceDialer {
        ServiceDialer {
            member: self.member.clone(),
            coordinator: self.connection_coordinator(),
            gate: self.gate.clone(),
            relay: self.member_relay.clone(),
        }
    }
    pub(super) async fn connect_service(
        &self,
        peer: iroh_base::EndpointId,
        alpn: &[u8],
    ) -> Result<ServiceConnection, JsValue> {
        self.check_store().await?;
        let address = self.service_target_address(peer)?;
        self.service_dialer()
            .connect(
                address,
                alpn,
                n0_future::time::Instant::now() + self.caller_budget,
                tokio_util::sync::CancellationToken::new(),
            )
            .await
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
            let (mut send, mut recv) = flow
                .halves
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| error("service stream already opened"))?;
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
                    let pairs = Arc::new(Pairings::default());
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
                                let Ok(Ok(Some(mut pair))) = n0_future::time::timeout(
                                    budget.saturating_sub(opening.elapsed()),
                                    pairs.match_stream(service, stream),
                                )
                                .await
                                else {
                                    return;
                                };
                                let data_id = pair.data.streams().0.id().into();
                                let Ok(origin) = MemberPair::origin(&connection, service, data_id)
                                else {
                                    return;
                                };
                                let (transport, stream) =
                                    ServiceConnection::paired(connection, pair);
                                files.receive_member(transport, stream, origin);
                            } else {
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

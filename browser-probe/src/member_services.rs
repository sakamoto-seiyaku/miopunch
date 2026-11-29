//! Business streams owned separately from the browser's selected member session.
use super::*;
use crate::data_stream::DataStream;
use iroh::endpoint::{MemberConnection, MemberStream, MemberStreamLease, StreamControl};
use std::{io, ops::Deref};

pub(super) use crate::member_service::FUSED_MEMBER_ALPN;
use crate::member_service::MemberService;

pub(super) fn service_tag(alpn: &[u8]) -> Option<u8> {
    MemberService::from_alpn(alpn).map(|service| service as u8)
}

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
    stream: u64,
    _lease: MemberStreamLease,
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
    pub(super) fn refresh(&self, saved: &SavedNode, network_changed: bool) -> bool {
        let Some(flow) = self.flow.upgrade() else {
            return false;
        };
        if network_changed || !BrowserGate::permits(saved, flow.member.remote_id(), &self.alpn) {
            flow.control.abort(1u32.into());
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
            _lease: lease,
        }))
    }
    fn track(&self, gate: &BrowserGate, alpn: &[u8]) -> Result<(), JsValue> {
        let Self::Member(flow) = self else {
            return Ok(());
        };
        let mut state = gate.0.lock().unwrap();
        let saved = state.saved.as_ref().ok_or_else(rejected)?;
        let scope = ServiceScope {
            flow: Arc::downgrade(flow),
            alpn: alpn.to_vec(),
        };
        if !scope.refresh(saved, false) {
            return Err(rejected());
        }
        state
            .service_streams
            .retain(|scope| scope.flow.strong_count() != 0);
        state.service_streams.push(scope);
        Ok(())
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
            Self::Legacy(connection) => connection.close(code, reason),
            Self::Member(flow) if code != 0u32.into() => flow.control.abort(code),
            Self::Member(_) => {}
        }
    }
    pub(super) async fn closed(&self) -> iroh::endpoint::ConnectionError {
        match self {
            Self::Legacy(connection) => connection.closed().await,
            Self::Member(flow) => {
                futures_util::future::select(
                    Box::pin(flow.member.closed()),
                    Box::pin(flow.control.stopped()),
                )
                .await;
                iroh::endpoint::ConnectionError::LocallyClosed
            }
        }
    }
    pub(super) fn peer_cancelled(&self) -> bool {
        match self {
            Self::Legacy(connection) => crate::file_transfer::peer_cancelled(connection),
            Self::Member(flow) => flow.control.stop_code() == Some(1u32.into()),
        }
    }
    pub(super) fn status(&self) -> serde_json::Value {
        let mut status = crate::file_transfer::path_status(self);
        if let Self::Member(flow) = self {
            status["stream"] = serde_json::json!(flow.stream);
        }
        status
    }
}
impl crate::file_transfer::FileTransport for ServiceConnection {
    fn status(&self) -> serde_json::Value {
        self.status()
    }
    fn abort(&self, code: u32, reason: &[u8]) {
        self.close(code.into(), reason);
    }
    fn peer_cancelled(&self) -> bool {
        self.peer_cancelled()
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

impl iroh::endpoint::MemberFusionAdmission for BrowserGate {
    async fn authorize(
        &self,
        connection: &iroh::endpoint::ControlConnection,
    ) -> io::Result<iroh::endpoint::ControlConfirmation> {
        send_wrapper::SendWrapper::new(self.authenticate(&connection.control_handle())).await?;
        let gate = self.clone();
        Ok(iroh::endpoint::ControlConfirmation::with_control(
            move |control| {
                Box::pin(async move {
                    if iroh::endpoint::EndpointAdmission::is_current(&gate, control) {
                        Ok(())
                    } else {
                        Err(io::ErrorKind::PermissionDenied.into())
                    }
                })
            },
        ))
    }
    async fn prepare_member_data(
        &self,
        connection: &iroh::endpoint::ControlConnection,
        allowed: &[u64],
    ) -> io::Result<Option<iroh::endpoint::AdmissionOutcome>> {
        send_wrapper::SendWrapper::new(async {
            crate::member_service::browser_bootstrap(connection, true).await?;
            let prepared = crate::connection_coordinator::prepare_control_session(
                None,
                &connection.control_handle(),
                self,
            )
            .await?;
            let gate = self.clone();
            prepared
                .into_outcome(
                    connection,
                    || allowed.to_vec(),
                    |prepared| {
                        iroh::endpoint::ControlConfirmation::with_control(move |control| {
                            Box::pin(send_wrapper::SendWrapper::new(async move {
                                prepared.confirm(&control.control_handle(), &gate).await
                            }))
                        })
                    },
                )
                .await
                .map(Some)
        })
        .await
    }
    fn is_current(&self, connection: &iroh::endpoint::ControlConnection) -> bool {
        iroh::endpoint::EndpointAdmission::is_current(self, connection)
    }
    fn custom_data_transports(&self) -> Vec<u64> {
        let state = self.0.lock().unwrap();
        let mut transports = Vec::new();
        if state
            .member_data
            .as_ref()
            .is_some_and(|data| data.permitted())
        {
            transports.push(crate::member_data::DATA_TRANSPORT_ID);
        }
        #[cfg(feature = "rtc-probe")]
        if state.rtc.as_ref().is_some_and(|rtc| rtc.resource_allowed()) {
            transports.push(crate::rtc_transport::TRANSPORT_ID);
        }
        transports
    }
    fn permits_restricted_contact(&self, address: &iroh_base::CustomAddr) -> bool {
        let state = self.0.lock().unwrap();
        let Some(resources) = state.saved.as_ref().and_then(|saved| saved.resources.as_ref()) else {
            return false;
        };
        resources.mqtt.iter().any(|facility| {
            facility.check_allowed(&resources.disabled).is_ok()
                && facility.service_tag().is_ok_and(|tag| {
                    crate::mqtt_datagram::route_from_addr(address, Some(tag)).is_ok()
                })
        }) || resources.irc.iter().any(|entry| {
            entry.facility.check_allowed(&resources.disabled).is_ok()
                && entry.facility.service_tag().is_ok_and(|tag| {
                    crate::irc_datagram::route_from_addr(address, tag).is_ok()
                })
        })
    }
    fn business_released(&self, connection: &Connection) {
        iroh::endpoint::EndpointAdmission::business_released(self, connection);
    }
}

#[derive(Clone)]
pub(super) struct ServiceDialer {
    member: iroh::endpoint::MemberFusionEndpoint,
    coordinator: crate::connection_coordinator::ConnectionCoordinator,
    gate: BrowserGate,
}
impl ServiceDialer {
    pub(super) async fn connect_classified(
        &self,
        address: EndpointAddr,
        alpn: &[u8],
        deadline: n0_future::time::Instant,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<ServiceConnection, crate::connection_coordinator::ContactDialFailure> {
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
                .map(ServiceConnection::Legacy);
        }
        let service =
            service_tag(alpn).ok_or(Failure::Terminal(ConnectError::ProtocolUnsupported))?;
        let work = async {
            let member = self
                .member
                .connect(address.clone())
                .await
                .map_err(|error| match error.kind() {
                    io::ErrorKind::PermissionDenied => {
                        Failure::Terminal(ConnectError::IdentityOrAdmissionRejected)
                    }
                    io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => {
                        Failure::Terminal(ConnectError::InvalidControl)
                    }
                    io::ErrorKind::Unsupported => {
                        Failure::Terminal(ConnectError::ProtocolUnsupported)
                    }
                    _ => Failure::Unavailable(ConnectError::DataPathUnavailable),
                })?;
            let saved = self
                .gate
                .installed()
                .await
                .map_err(|_| Failure::Terminal(ConnectError::IdentityOrAdmissionRejected))?;
            if !BrowserGate::permits(&saved, address.id, alpn) {
                return Err(Failure::Terminal(ConnectError::IdentityOrAdmissionRejected));
            }
            let mut stream = member
                .open_bi()
                .await
                .map_err(|_| Failure::Unavailable(ConnectError::DataPathUnavailable))?;
            stream
                .streams()
                .0
                .write_all(&[service])
                .await
                .map_err(|_| Failure::Unavailable(ConnectError::DataPathUnavailable))?;
            let transport = ServiceConnection::member(member, stream);
            transport
                .track(&self.gate, alpn)
                .map_err(|_| Failure::Terminal(ConnectError::IdentityOrAdmissionRejected))?;
            Ok(transport)
        };
        tokio::select! {
            _ = cancel.cancelled() => Err(Failure::Terminal(ConnectError::Cancelled)),
            result = n0_future::time::timeout(deadline.saturating_duration_since(n0_future::time::Instant::now()), work)
                => result.unwrap_or(Err(Failure::Unavailable(ConnectError::DeadlineExceeded))),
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
        }
    }
    pub(super) async fn connect_service(
        &self,
        peer: iroh_base::EndpointId,
        alpn: &[u8],
    ) -> Result<ServiceConnection, JsValue> {
        self.check_store().await?;
        self.service_dialer()
            .connect(
                self.target_address(peer)?,
                alpn,
                n0_future::time::Instant::now() + self.caller_budget,
                tokio_util::sync::CancellationToken::new(),
            )
            .await
    }
}

pub(super) fn receive_members(
    incoming: &std::rc::Rc<incoming::IncomingDispatcher>,
    member: &iroh::endpoint::MemberFusionEndpoint,
    gate: &BrowserGate,
    files: &std::rc::Rc<files::BrowserFiles>,
    clipboard: &std::rc::Rc<clipboard_host::BrowserClipboard>,
    budget: Duration,
) {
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
    let files = files.clone();
    let clipboard = clipboard.clone();
    wasm_bindgen_futures::spawn_local(async move {
        while let Some(Ok(connection)) = member.accept().await {
            let gate = gate.clone();
            let files = files.clone();
            let clipboard = clipboard.clone();
            wasm_bindgen_futures::spawn_local(async move {
                use futures_util::{StreamExt, stream::FuturesUnordered};
                let mut handlers = FuturesUnordered::new();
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
                    let files = files.clone();
                    let clipboard = clipboard.clone();
                    handlers.push(async move {
                        let Ok(Ok(mut stream)) =
                            n0_future::time::timeout(budget, incoming.accept()).await
                        else {
                            return;
                        };
                        let mut tag = [0];
                        if stream.streams().1.read_exact(&mut tag).await.is_err() {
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
                                match tag[0] {
                                    value
                                        if MemberService::from_tag(value)
                                            == Some(MemberService::Ping) =>
                                    {
                                        access.member(peer)
                                    }
                                    value
                                        if MemberService::from_tag(value)
                                            == Some(MemberService::Files) =>
                                    {
                                        access.can_receive(peer)
                                    }
                                    value
                                        if MemberService::from_tag(value)
                                            == Some(MemberService::Clipboard) =>
                                    {
                                        crate::clipboard::permitted(&access, peer)
                                    }
                                    _ => false,
                                }
                            });
                        if !allowed {
                            stream.control().abort(1u32.into());
                            return;
                        }
                        if tag[0] == MemberService::Ping as u8 {
                            let (send, recv) = stream.streams();
                            let mut ping = [0; 4];
                            if recv.read_exact(&mut ping).await.is_ok() && ping == *b"PING" {
                                let _ = send.write_all(b"PONG").await;
                                let _ = send.finish();
                            }
                            return;
                        }
                        let transport = ServiceConnection::member(connection, stream);
                        let Some(service) = MemberService::from_tag(tag[0]) else {
                            return;
                        };
                        if transport.track(&gate, service.legacy_alpn()).is_err() {
                            return;
                        }
                        if tag[0] == MemberService::Files as u8 {
                            files.receive(transport).await;
                        } else {
                            let request = clipboard.state.request();
                            let _ = clipboard.run(transport, request).await;
                        }
                    });
                }
            });
        }
    });
}

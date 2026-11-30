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
    pub(super) fn is_live(&self) -> bool { self.flow.strong_count() != 0 }
    pub(super) fn refresh(&self, saved: &SavedNode, network_changed: bool) -> bool {
        let Some(flow) = self.flow.upgrade() else {
            return false;
        };
        if network_changed || !BrowserGate::permits(saved, flow.member.remote_id(), &self.alpn) {
            flow.control.abort(
                if self.alpn == crate::file_transfer::FILE_ALPN {
                    crate::file_transfer::stop_code(crate::file_transfer::FileError::AccessRevoked)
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
            _lease: lease,
        }))
    }
    fn track(&self, gate: &BrowserGate, alpn: &[u8]) -> Result<(), JsValue> {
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
            },
            Self::Member(flow) if code != 0u32.into() => flow.control.abort(code),
            Self::Member(_) => {}
        }
    }
    pub(super) async fn closed(&self) -> iroh::endpoint::ConnectionError {
        match self {
            Self::Legacy(connection) => connection.closed().await,
            Self::Member(flow) => {
                crate::member_service::stream_end(&flow.control).await;
                iroh::endpoint::ConnectionError::LocallyClosed
            }
        }
    }
    pub(crate) fn peer_error(&self) -> Option<crate::file_transfer::FileError> {
        match self {
            Self::Legacy(connection) => crate::file_transfer::peer_error(connection),
            Self::Member(flow) => flow.control.stop_code().and_then(|code| crate::file_transfer::stop_error(code.into_inner())),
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
    fn peer_error(&self) -> Option<crate::file_transfer::FileError> {
        self.peer_error()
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



#[derive(Clone)]
pub(super) struct ServiceDialer {
    member: iroh::endpoint::MemberFusionEndpoint,
    coordinator: crate::connection_coordinator::ConnectionCoordinator,
    gate: BrowserGate,
    relay: crate::shared_member_relay::MemberRelay,
}
impl ServiceDialer {
    async fn acquire_member(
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
        Ok(member)
    }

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
            let member = self.acquire_member(address, alpn).await?;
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

    pub(super) fn service_target_address(&self, peer: iroh::EndpointId) -> Result<EndpointAddr, JsValue> {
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
        let saved = self.gate.installed().await
            .map_err(|_| error(crate::connection_coordinator::ConnectError::IdentityOrAdmissionRejected))?;
        if !BrowserGate::permits(&saved, peer, alpn) {
            return Err(error(crate::connection_coordinator::ConnectError::IdentityOrAdmissionRejected));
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
                | crate::connection_coordinator::ContactDialFailure::Terminal(cause) => error(cause),
            })?;
        let (contact, sent, received) = n0_future::time::timeout(Duration::from_secs(5), async {
            let mut stream = member.open_bi().await.map_err(error)?;
            stream.streams().0.write_all(&[MemberService::Ping as u8])
                .await.map_err(error)?;
            let contact = ServiceConnection::member(member, stream);
            contact.track(&self.gate, alpn)?;
            let ServiceConnection::Member(flow) = &contact else {
                unreachable!("constructed member service contact");
            };
            let (mut send, mut recv) = flow.halves.lock().unwrap().take()
                .ok_or_else(|| error("service stream already opened"))?;
            send.write_all(b"PING").await.map_err(error)?;
            send.finish().map_err(error)?;
            let sent = n0_future::time::Instant::now();
            let reply = recv.read_to_end(64).await.map_err(error)?;
            if reply != b"PONG" {
                return Err(error("invalid product Ping reply"));
            }
            Ok::<_, JsValue>((contact, sent, n0_future::time::Instant::now()))
        }).await.map_err(error)??;
        serde_json::to_string(&serde_json::json!({"reply":"PONG", "transport":contact.status(),
            "timing":{"queue_ms":(sent-queued).as_secs_f64()*1000.0,
                "response_ms":(received-sent).as_secs_f64()*1000.0}})).map_err(error)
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
                let relay_paths = relay.maintain(&connection, budget, || !has_direct(&connection), |address| {
                    validate_relay_path(&endpoint, &gate, &connection, budget, address)
                });
                let business = async {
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
                    let endpoint = endpoint.clone();
                    let relay = relay.clone();
                    let files = files.clone();
                    let clipboard = clipboard.clone();
                    handlers.push(async move {
                        let opening = n0_future::time::Instant::now();
                        let Ok(Ok(mut stream)) = n0_future::time::timeout(budget, incoming.accept()).await else { return };
                        if stream.is_relay() {
                            match read_operation(&mut stream).await {
                                Ok(ATTACH) => { let _ = relay.attach(&connection, stream).await; }
                                Ok(OFFER) if !has_direct(&connection) => {
                                    if let Ok(address) = relay.receive_offer(&connection, stream).await {
                                        validate_relay_path(&endpoint, &gate, &connection, budget, address).await;
                                    }
                                }
                                _ => {}
                            }
                            return;
                        }
                        let Ok(Ok((service, stream))) = n0_future::time::timeout(
                            budget.saturating_sub(opening.elapsed()), MemberService::classify(stream)
                        ).await else { return };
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
                                    MemberService::Ping => access.member(peer),
                                    MemberService::Files => access.can_receive(peer),
                                    MemberService::Clipboard => crate::clipboard::permitted(&access, peer),
                                    _ => false,
                                }
                            });
                        if !allowed {
                            let code = if service == MemberService::Files {
                                crate::file_transfer::stop_code(crate::file_transfer::FileError::Rejected)
                            } else {
                                1
                            };
                            stream.control().abort(code.into());
                            return;
                        }
                        if service == MemberService::Ping {
                            let _ = crate::member_service::serve_ping(stream, Duration::from_secs(5)).await;
                            return;
                        }
                        let transport = ServiceConnection::member(connection, stream);
                        if transport.track(&gate, service.legacy_alpn()).is_err() {
                            return;
                        }
                        if service == MemberService::Files {
                            files.receive(transport).await;
                        } else {
                            let _ = clipboard.run(transport).await;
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
    let target = EndpointAddr::new(member.remote_id()).with_addrs([iroh::TransportAddr::Custom(address)]);
    let permits = |path: &iroh::TransportAddr| gate.permits_repair_survival(original, path);
    let check = |_: &Connection, _: &ControlHandle| {
        if member.close_reason().is_some() || has_direct(member) {
            Err(io::ErrorKind::Interrupted.into())
        } else {
            Ok(())
        }
    };
    let validate = async {
        let mut path = validate_candidates(endpoint, original, &control, target, &permits, &check).await?;
        path.retain_candidate()
    };
    let _ = n0_future::time::timeout(budget, validate).await;
}

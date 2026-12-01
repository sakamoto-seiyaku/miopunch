//! Browser member ownership. Native traversal stays in the native backend.
use super::{
    ConnectOptions, ConnectingError, Connection, ConnectionError, ControlConfirmation,
    ControlConnection, ControlExchange, ControlMessageFormat, DataPathPermit, EndpointId,
    ExportKeyingMaterialError, PathId, PathList, RecvStream, RelayResourceUse, RestrictedEndpoint,
    SendStream, Side, TransportAddr, WeakControlConnection,
    restricted::{AdmissionOutcome, BoxFuture, DynEndpointAdmission},
};
use n0_future::time::{self, Duration, Instant};
use futures_util::{Stream, StreamExt, stream as streams};
use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

#[path = "session.rs"]
mod session;
pub use session::MemberFusionEvent;
use session::*;
pub(super) use session::{MEMBER_ADMISSION_DENIED, SUPERSEDED_REASON};
#[path = "stream.rs"]
mod stream;
use stream::*;

#[path = "activity.rs"]
mod activity;
pub use activity::MemberRetention;
use activity::{Activity, ActivityLease, StandbyPool};

/// Application authorization for the shared member protocol.
pub trait MemberFusionAdmission: std::fmt::Debug + Send + Sync {
    /// Authenticate the peer before selecting its data path.
    fn authorize<'a>(
        &'a self,
        connection: &'a ControlConnection,
    ) -> impl Future<Output = io::Result<ControlConfirmation>> + Send + 'a;
    /// Optionally prepare an application-owned custom data path during restricted
    /// bootstrap. The default keeps the endpoint's original native behavior.
    fn prepare_member_data<'a>(
        &'a self,
        _connection: &'a ControlConnection,
        _allowed: &'a [u64],
    ) -> impl Future<Output = io::Result<Option<AdmissionOutcome>>> + Send + 'a {
        async { Ok(None) }
    }

    /// Recheck authorization before publishing a selected session.
    fn is_current(&self, connection: &ControlConnection) -> bool;
    /// Custom carriers permitted to transport admitted member data.
    fn custom_data_transports(&self) -> Vec<u64> {
        Vec::new()
    }
    /// Whether an initial custom path is permitted only for restricted contact.
    fn permits_restricted_contact(&self, _: &iroh_base::CustomAddr) -> bool {
        false
    }
    /// Publish a newly admitted member session to the application.
    fn business_released(&self, _: &Connection) {}
}

#[derive(Debug)]
struct Admission<A> {
    inner: A,
    fusion: Arc<Fusion>,
    alpn: Vec<u8>,
    fallback: Arc<dyn DynEndpointAdmission>,
    custom: Option<Vec<u64>>,
}
impl<A: MemberFusionAdmission> DynEndpointAdmission for Admission<A> {
    fn alternate_protocol(&self, alpn: &[u8]) -> Option<&dyn DynEndpointAdmission> {
        (alpn != self.alpn).then_some(self.fallback.as_ref())
    }
    fn admit<'a>(
        &'a self,
        control: &'a ControlConnection,
    ) -> BoxFuture<'a, io::Result<AdmissionOutcome>> {
        Box::pin(async move {
            let confirmation = self.inner.authorize(control).await?;
            let mut custom = self.inner.custom_data_transports();
            if let Some(allowed) = &self.custom {
                custom.retain(|id| allowed.contains(id));
            }
            if control.paths().iter().any(|path| {
                path.id() == PathId::ZERO
                    && matches!(path.remote_addr(), TransportAddr::Custom(address)
                        if self.inner.permits_restricted_contact(address))
            }) {
                return self.inner.prepare_member_data(control, &custom).await?
                    .ok_or_else(|| io::ErrorKind::NotConnected.into());
            }
            let path = control
                .paths()
                .iter()
                .find(|path| match path.remote_addr() {
                    TransportAddr::Relay(url) => control
                        .endpoint
                        .inner
                        .static_config
                        .relay_resource_policy
                        .allows(url, RelayResourceUse::DataRelay),
                    TransportAddr::Custom(addr) => custom.contains(&addr.id()),
                    _ => false,
                })
                .map(|path| path.id());
            let path = path.ok_or(io::ErrorKind::NotConnected)?;
            let permit = control.qualify_data_path(path, custom).await?;
            Ok(AdmissionOutcome::AcceptWithConfirmation {
                permit,
                confirmation,
            })
        })
    }
    /// Recheck authorization before publishing a selected session.
    fn is_current(&self, control: &ControlConnection) -> bool {
        self.inner.is_current(control)
    }
    /// Publish a newly admitted member session to the application.
    fn business_released(&self, connection: &Connection) {
        self.inner.business_released(connection);
    }
    fn application_protocol(&self) -> bool {
        true
    }
    fn member_fusion(&self) -> Option<&Fusion> {
        Some(&self.fusion)
    }
}

pub(super) struct SharedOwner {
    fusion: Arc<Fusion>,
    incoming: mpsc::UnboundedReceiver<Result<Weak<Live>, ConnectingError>>,
}
pub(super) fn shared_policy(
    alpn: &[u8],
    admission: impl MemberFusionAdmission + 'static,
    fallback: Arc<dyn DynEndpointAdmission>,
    custom: Option<Vec<u64>>,
    retention: MemberRetention,
    timeout: Duration,
) -> (Arc<dyn DynEndpointAdmission>, SharedOwner) {
    let (selected, incoming) = mpsc::unbounded_channel();
    let fusion = Arc::new(Fusion {
        peers: Mutex::default(),
        shutdown: CancellationToken::new(),
        selected,
        retention,
        timeout,
        standby: Arc::default(),
    });
    let policy = Admission {
        inner: admission,
        fusion: fusion.clone(),
        alpn: alpn.to_vec(),
        fallback,
        custom,
    };
    (Arc::new(policy), SharedOwner { fusion, incoming })
}
impl SharedOwner {
    pub(super) fn attach(
        self,
        endpoint: RestrictedEndpoint,
        alpn: &[u8],
        setup: Duration,
    ) -> MemberFusionEndpoint {
        MemberFusionEndpoint(Arc::new(EndpointOwner {
            endpoint,
            fusion: self.fusion,
            alpn: alpn.to_vec(),
            setup,
            incoming: tokio::sync::Mutex::new(self.incoming),
        }))
    }
}
#[derive(Debug)]
struct EndpointOwner {
    endpoint: RestrictedEndpoint,
    fusion: Arc<Fusion>,
    alpn: Vec<u8>,
    setup: Duration,
    incoming: tokio::sync::Mutex<mpsc::UnboundedReceiver<Result<Weak<Live>, ConnectingError>>>,
}
impl Drop for EndpointOwner {
    fn drop(&mut self) {
        self.fusion.shutdown.cancel();
    }
}
#[derive(Clone, Debug)]
/// Browser node ownership of selected member sessions and pending dials.
pub struct MemberFusionEndpoint(Arc<EndpointOwner>);
impl MemberFusionEndpoint {
    /// Return this endpoint identity.
    pub fn id(&self) -> EndpointId {
        self.0.endpoint.id()
    }
    /// Join a pending dial or reuse the selected session for this peer.
    pub async fn connect(&self, target: super::EndpointAddr) -> io::Result<MemberConnection> {
        self.connect_with_relay_candidates(target, streams::empty()).await
    }

    /// Race ordinary bootstrap with discovered member relay routes under
    /// the same shared dial and selection.
    pub async fn connect_with_relay_candidates(
        &self,
        target: super::EndpointAddr,
        candidates: impl Stream<Item = iroh_base::CustomAddr> + Send + 'static,
    ) -> io::Result<MemberConnection> {
        let peer = self.0.fusion.peer(target.id);
        let mut changed = peer.changed.subscribe();
        let dial = {
            let mut state = peer.state.lock().expect("member peer lock");
            if let Some(connection) = state.connection() {
                return Ok(connection);
            }
            match state.dial.as_ref().and_then(|dial| dial.join()) {
                Some(waiter) => waiter,
                None => {
                    let dial = Arc::new(Dial::new(self.0.fusion.shutdown.child_token(), false));
                    let waiter = dial.join().expect("new dial");
                    state.dial = Some(dial.clone());
                    let endpoint = self.clone();
                    let peer = peer.clone();
                    n0_future::task::spawn(async move {
                        let result = tokio::select! {
                            _ = dial.cancel.cancelled() => Err(io::ErrorKind::Interrupted.into()),
                            result = endpoint.dial_routes(target, candidates) => result,
                        };
                        let mut state = peer.state.lock().expect("member peer lock");
                        dial.state.lock().expect("member dial lock").result =
                            Some(result.map_err(Arc::new));
                        if state
                            .dial
                            .as_ref()
                            .is_some_and(|current| Arc::ptr_eq(current, &dial))
                        {
                            state.dial = None;
                        }
                        peer.changed.send_modify(|_| {});
                    });
                    waiter
                }
            }
        };
        time::timeout(self.0.setup, async {
            loop {
                {
                    let state = peer.state.lock().expect("member peer lock");
                    if let Some(connection) = state.connection() {
                        dial.0.satisfy();
                        return Ok(connection);
                    }
                    if state.incoming == 0 {
                        let result = dial.0.state.lock().expect("member dial lock");
                        if let Some(Err(error)) = &result.result {
                            return Err(io::Error::new(error.kind(), error.clone()));
                        }
                    }
                }
                changed.changed().await.map_err(io::Error::other)?;
            }
        })
        .await
        .map_err(|_| io::ErrorKind::TimedOut)?
    }

    async fn dial_routes(
        &self,
        target: super::EndpointAddr,
        candidates: impl Stream<Item = iroh_base::CustomAddr>,
    ) -> io::Result<()> {
        let deadline = Instant::now() + self.0.setup;
        let id = target.id;
        let connect = |address, route| async move {
            let mut options = ConnectOptions::new().with_caller_deadline(deadline);
            if let Some(route) = route {
                options = options.with_bootstrap_route(route);
            }
            let connecting = self.0.endpoint.connect_with_opts(address, &self.0.alpn, options)
                .await.map_err(io::Error::other)?;
            connecting.await.map(|_| ()).map_err(|error| {
                let kind = match &error {
                    ConnectingError::AdmissionFailed { reason, .. } => reason.kind(),
                    ConnectingError::LocallyRejected { .. } => io::ErrorKind::PermissionDenied,
                    _ => io::ErrorKind::NotConnected,
                };
                io::Error::new(kind, error)
            })
        };
        let member = candidates.map(|address| {
            let route = TransportAddr::Custom(address);
            connect(super::EndpointAddr::new(id).with_addrs([route.clone()]), Some(route))
        }).buffer_unordered(16);
        let results = streams::select(streams::once(connect(target, None)), member);
        futures_util::pin_mut!(results);
        let mut failure = io::Error::from(io::ErrorKind::NotConnected);
        while let Some(result) = results.next().await {
            match result {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => return Err(error),
                Err(error) => failure = error,
            }
        }
        Err(failure)
    }
    /// Receive the next selected session independently of its dialing direction.
    pub async fn accept(&self) -> Option<Result<MemberConnection, ConnectingError>> {
        let mut incoming = self.0.incoming.lock().await;
        loop {
            let result = tokio::select! {
                _ = self.0.fusion.shutdown.cancelled() => return None,
                result = incoming.recv() => result?,
            };
            match result {
                Ok(connection) => {
                    if let Some(connection) = connection.upgrade() {
                        return Some(Ok(MemberConnection(connection)));
                    }
                }
                Err(error) => return Some(Err(error)),
            }
        }
    }
    /// Cancel this owner and close its retained sessions.
    pub async fn close(&self) {
        self.0.fusion.shutdown.cancel();
    }
}

#[derive(Debug)]
pub(super) struct Fusion {
    peers: Mutex<HashMap<EndpointId, Weak<Peer>>>,
    shutdown: CancellationToken,
    selected: mpsc::UnboundedSender<Result<Weak<Live>, ConnectingError>>,
    retention: MemberRetention,
    timeout: Duration,
    standby: Arc<StandbyPool>,
}
impl Fusion {
    fn peer(&self, id: EndpointId) -> Arc<Peer> {
        let mut peers = self.peers.lock().expect("member peers lock");
        if let Some(peer) = peers.get(&id).and_then(Weak::upgrade) {
            return peer;
        }
        peers.retain(|_, peer| peer.strong_count() != 0);
        let peer = Arc::new(Peer::default());
        peers.insert(id, Arc::downgrade(&peer));
        peer
    }
    pub(super) fn candidate(&self, connection: &Connection) -> Candidate {
        let peer = self.peer(connection.remote_id());
        let incoming = connection.side().is_server();
        if incoming {
            peer.state.lock().expect("member peer lock").incoming += 1;
        }
        Candidate {
            peer,
            incoming,
            qualified: None,
            shutdown: self.shutdown.clone(),
            retention: self.retention,
            handoff_timeout: self.timeout,
        }
    }
    pub(super) async fn publish(
        &self,
        selection: Selection,
        connection: &Connection,
        control: &ControlConnection,
        policy: &dyn DynEndpointAdmission,
        permit: DataPathPermit,
        _: Option<Arc<std::sync::atomic::AtomicBool>>,
        _: impl FnOnce() -> io::Error,
    ) -> io::Result<()> {
        control
            .endpoint
            .inner
            .authorize_candidates(
                connection.remote_id(),
                connection.stable_id(),
                permit.allowed_data_custom_ids.clone(),
                None,
            )
            .await?;
        permit.check(control).await?;
        if !policy.is_current(control) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        connection.enable_member_control_reserve();
        policy.business_released(connection);
        let standby = match self.retention {
            MemberRetention::IdleTimeout(_) => None,
            MemberRetention::Standby(limit) => {
                Some((self.standby.clone(), limit, connection.clone()))
            }
        };
        let activity = Arc::new(Activity::new(standby));
        let live = MemberConnection(Arc::new(Live {
            connection: connection.clone(),
            activity,
        }));
        live.0.activity.offer_standby();
        selection.peer.state.lock().expect("member peer lock").live = Some(live.clone());
        let _ = self.selected.send(Ok(Arc::downgrade(&live.0)));
        selection.peer.changed.send_modify(|_| {});
        let peer = selection.peer.clone();
        let shutdown = selection.shutdown.clone();
        let retention = selection.retention;
        let handoff = selection.handoff_timeout;
        n0_future::task::spawn(async move {
            tokio::select! {
                _ = connection_closed(live.clone()) => {},
                _ = shutdown.cancelled() => live.0.connection.close(0u32.into(), b"member owner ended"),
                _ = live.0.activity.retain(&live.0.connection, retention, handoff) => {},
            }
            live.0.activity.end();
            let mut state = peer.state.lock().expect("member peer lock");
            if state
                .live
                .as_ref()
                .is_some_and(|other| other.stable_id() == live.stable_id())
            {
                state.live = None;
            }
            peer.changed.send_modify(|_| {});
        });
        Ok(())
    }
}
async fn connection_closed(connection: MemberConnection) {
    connection.closed().await;
}
#[derive(Debug)]
struct Live {
    connection: Connection,
    activity: Arc<Activity>,
}
#[derive(Clone, Debug)]
/// An admitted browser member session with independently owned business streams.
pub struct MemberConnection(Arc<Live>);
impl MemberConnection {
    /// Authenticated metadata for a platform adapter. Business operations use leased streams.
    pub fn connection(&self) -> &Connection {
        &self.0.connection
    }
    /// Return the local identity of the original QUIC connection.
    pub fn stable_id(&self) -> usize {
        self.0.connection.stable_id()
    }
    /// Return the authenticated remote node identity.
    pub fn remote_id(&self) -> EndpointId {
        self.0.connection.remote_id()
    }
    /// Return this endpoint role in the original QUIC handshake.
    pub fn side(&self) -> Side {
        self.0.connection.side()
    }
    /// Return the transport termination reason, when closed.
    pub fn close_reason(&self) -> Option<ConnectionError> {
        self.0.connection.close_reason()
    }
    /// Whether deterministic member selection replaced this transport.
    pub fn was_superseded(&self) -> bool {
        matches!(self.close_reason(), Some(ConnectionError::ApplicationClosed(ref close)) if close.error_code == 0u32.into() && close.reason.as_ref() == SUPERSEDED_REASON)
    }
    /// Wait for the original transport to terminate.
    pub async fn closed(&self) -> ConnectionError {
        self.0.connection.closed().await
    }
    /// Inspect the current paths of the original QUIC connection.
    pub fn paths(&self) -> PathList<'_> {
        self.0.connection.paths()
    }
    /// Terminate the whole node-owned member session.
    pub fn close(&self, code: super::VarInt, reason: &[u8]) {
        self.0.connection.close(code, reason);
    }
    /// Derive keying material bound to this original TLS session.
    pub fn export_keying_material(
        &self,
        output: &mut [u8],
        label: &[u8],
        context: &[u8],
    ) -> Result<(), ExportKeyingMaterialError> {
        self.0
            .connection
            .export_keying_material(output, label, context)
    }
    /// Open an independent ordinary business stream.
    pub async fn open_bi(&self) -> io::Result<MemberStream> {
        self.open_bi_with_priority(0).await
    }

    /// Open a business stream with a local send priority. Higher values send
    /// first when ready on the same path. The priority applies before the
    /// activity prefix is queued and is never sent to the peer.
    pub async fn open_bi_with_priority(&self, priority: i32) -> io::Result<MemberStream> {
        self.open(StreamKind::Business, priority).await
    }

    /// Open an auxiliary control stream without occupying a business path slot.
    pub async fn open_business_control(&self) -> io::Result<MemberStream> {
        self.open(StreamKind::BusinessControl, 2).await
    }

    /// Open a relay stream on this connection without claiming a business or
    /// maintenance activity lease.
    pub async fn open_relay_bi(&self) -> io::Result<MemberStream> {
        self.open(StreamKind::Relay, 0).await
    }

    async fn open(&self, kind: StreamKind, priority: i32) -> io::Result<MemberStream> {
        let mut lease = self.0.activity.lease(kind)?;
        let (mut send, recv) = self
            .0
            .connection
            .open_member_bi()
            .await
            .map_err(io::Error::other)?;
        if let Some(lease) = &mut lease {
            lease.claim_path(&send)?;
        }
        if kind == StreamKind::BusinessControl {
            send.mark_member_control().map_err(io::Error::other)?;
        }
        kind.write_prefix(&mut send, priority).await?;
        Ok(MemberStream {
            send,
            recv,
            kind,
            lease: MemberStreamLease(lease),
        })
    }
    /// Accept a stream before consuming its activity tag.
    pub async fn incoming_bi(&self) -> io::Result<IncomingMemberStream> {
        let (send, recv) = self
            .0
            .connection
            .accept_bi()
            .await
            .map_err(io::Error::other)?;
        Ok(IncomingMemberStream {
            send,
            recv,
            connection: self.clone(),
        })
    }
}
#[derive(Debug)]
/// An incoming stream whose activity tag has not yet been consumed.
pub struct IncomingMemberStream {
    send: SendStream,
    recv: RecvStream,
    connection: MemberConnection,
}
impl IncomingMemberStream {
    /// Receive the next selected session independently of its dialing direction.
    pub async fn accept(mut self) -> io::Result<MemberStream> {
        let kind = StreamKind::dispatched_kind(read_stream_kind(&mut self.recv).await?)?;
        let mut lease = self.connection.0.activity.lease(kind)?;
        if let Some(lease) = &mut lease {
            lease.claim_path(&self.send)?;
            lease.track_maintenance(&self.send);
        }
        if kind == StreamKind::BusinessControl {
            self.send.mark_member_control().map_err(io::Error::other)?;
            self.send.set_priority(2).map_err(io::Error::other)?;
        }
        Ok(MemberStream {
            send: self.send,
            recv: self.recv,
            kind,
            lease: MemberStreamLease(lease),
        })
    }
}
#[derive(Debug)]
/// The two halves of one admitted member business stream.
pub struct MemberStream {
    send: SendStream,
    recv: RecvStream,
    kind: StreamKind,
    lease: MemberStreamLease,
}
impl MemberStream {
    /// Whether the stream belongs to the member relay transport.
    pub fn is_relay(&self) -> bool {
        self.kind == StreamKind::Relay
    }

    /// Whether this stream carries a local business-activity lease.
    pub fn is_business(&self) -> bool {
        self.lease.0.as_ref().is_some_and(ActivityLease::is_business)
    }
    /// Whether this stream carries the auxiliary member channel control.
    pub fn is_business_control(&self) -> bool {
        self.kind == StreamKind::BusinessControl
    }
    /// Observe or cancel this stream independently from the connection.
    pub fn control(&self) -> super::StreamControl {
        self.send.control()
    }
    /// Borrow the original QUIC stream halves.
    pub fn streams(&mut self) -> (&mut SendStream, &mut RecvStream) {
        (&mut self.send, &mut self.recv)
    }
    /// Transfer the stream halves and their session lifetime holder.
    pub fn into_parts(self) -> (SendStream, RecvStream, MemberStreamLease) {
        (self.send, self.recv, self.lease)
    }
}
#[derive(Debug)]
/// Retains the original member session for one business stream.
pub struct MemberStreamLease(Option<ActivityLease>);

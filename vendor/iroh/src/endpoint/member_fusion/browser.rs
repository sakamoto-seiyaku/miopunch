//! Browser member ownership. Native traversal stays in the native backend.
use super::{
    ConnectOptions, ConnectingError, Connection, ConnectionError, ControlConfirmation,
    ControlConnection, ControlExchange, ControlMessageFormat, DataPathPermit, EndpointId,
    ExportKeyingMaterialError, PathId, PathList, RecvStream, RelayResourceUse, RestrictedEndpoint,
    SendStream, Side, TransportAddr, WeakControlConnection,
    restricted::{AdmissionOutcome, BoxFuture, DynEndpointAdmission},
};
use futures_util::{Stream, StreamExt, stream as streams};
use n0_future::time::{self, Duration, Instant};
use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[path = "building.rs"]
mod building;
#[path = "session.rs"]
mod session;
pub use session::MemberFusionEvent;
use session::*;
pub(super) use session::{MEMBER_ADMISSION_DENIED, SUPERSEDED_REASON};
#[path = "stream.rs"]
mod stream;
pub use stream::{MemberStream, MemberStreamLease};
use stream::{OpeningFence, StreamKind, read_stream_kind};

#[path = "activity.rs"]
mod activity;
pub use activity::MemberRetention;
use activity::{Activity, StandbyPool};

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
                return self
                    .inner
                    .prepare_member_data(control, &custom)
                    .await?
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
}
pub(super) fn shared_policy(
    alpn: &[u8],
    admission: impl MemberFusionAdmission + 'static,
    fallback: Arc<dyn DynEndpointAdmission>,
    custom: Option<Vec<u64>>,
    _standby_recycle_grace: Option<Duration>,
    retention: MemberRetention,
    timeout: Duration,
) -> (Arc<dyn DynEndpointAdmission>, SharedOwner) {
    let fusion = Arc::new(Fusion {
        building: building::Building::default(),
        peers: Mutex::default(),
        shutdown: CancellationToken::new(),
        selected: SelectedQueue::default(),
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
    (Arc::new(policy), SharedOwner { fusion })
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
        }))
    }
}
#[derive(Debug)]
struct EndpointOwner {
    endpoint: RestrictedEndpoint,
    fusion: Arc<Fusion>,
    alpn: Vec<u8>,
    setup: Duration,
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
    /// Idle sessions currently occupying this endpoint's standby pool.
    /// Use live peer identities separately for deduplication. This snapshot
    /// excludes pending dials and does not reserve a place for a new one.
    pub fn standby_occupancy(&self) -> usize {
        self.0.fusion.standby.occupancy()
    }

    /// Return this endpoint identity.
    pub fn id(&self) -> EndpointId {
        self.0.endpoint.id()
    }

    /// Active construction peers in this endpoint's shared budget.
    #[cfg(feature = "miocube-test-hooks")]
    #[doc(hidden)]
    pub fn test_building_peers(&self) -> Vec<EndpointId> {
        self.0.fusion.building.active_peers()
    }

    /// Join a pending dial or reuse the selected session for this peer.
    pub async fn connect(&self, target: super::EndpointAddr) -> io::Result<MemberConnection> {
        self.connect_with_relay_candidates(target, streams::empty())
            .await
    }

    /// Race ordinary bootstrap with discovered member relay routes under
    /// the same shared dial and selection.
    pub async fn connect_with_relay_candidates(
        &self,
        target: super::EndpointAddr,
        candidates: impl Stream<Item = iroh_base::CustomAddr> + Send + 'static,
    ) -> io::Result<MemberConnection> {
        let deadline = Instant::now() + self.0.setup;
        let peer = self.0.fusion.peer(target.id);
        let acquire = peer.acquire(
            &self.0.fusion.shutdown,
            DialOptions { race_routes: true },
            DialFailurePolicy::WaitForIncoming,
            |attempt| {
                let endpoint = self.clone();
                n0_future::task::spawn(async move {
                    let result = attempt
                        .run_build(
                            &endpoint.0.fusion.building,
                            target.id,
                            deadline,
                            endpoint.dial_routes(target, candidates, deadline, attempt.cancel()),
                        )
                        .await;
                    attempt.complete(result);
                });
            },
        );
        tokio::select! { biased;
            _ = time::sleep_until(deadline) => Err(io::ErrorKind::TimedOut.into()),
            result = acquire => result,
        }
    }

    async fn dial_routes(
        &self,
        target: super::EndpointAddr,
        candidates: impl Stream<Item = iroh_base::CustomAddr>,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> io::Result<()> {
        let id = target.id;
        let connect = |address, route| async move {
            let mut options = ConnectOptions::new()
                .with_caller_deadline(deadline)
                .with_attempt_cancellation(cancel.clone());
            if let Some(route) = route {
                options = options.with_bootstrap_route(route);
            }
            let connecting = self
                .0
                .endpoint
                .connect_with_opts(address, &self.0.alpn, options)
                .await
                .map_err(io::Error::other)?;
            connecting.await.map(|_| ()).map_err(|error| {
                let kind = match &error {
                    ConnectingError::AdmissionFailed { reason, .. } => reason.kind(),
                    ConnectingError::LocallyRejected { .. } => io::ErrorKind::PermissionDenied,
                    _ => io::ErrorKind::NotConnected,
                };
                io::Error::new(kind, error)
            })
        };
        let member = candidates
            .map(|address| {
                let route = TransportAddr::Custom(address);
                connect(
                    super::EndpointAddr::new(id).with_addrs([route.clone()]),
                    Some(route),
                )
            })
            .buffer_unordered(16);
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
    /// Receive the latest live selection per peer in either dialing direction.
    pub async fn accept(&self) -> Option<Result<MemberConnection, ConnectingError>> {
        let fusion = &self.0.fusion;
        fusion.selected.recv(&fusion.shutdown).await.map(Ok)
    }
    /// Cancel this owner and close its retained sessions.
    pub async fn close(&self) {
        self.0.fusion.shutdown.cancel();
    }
}

#[derive(Debug)]
pub(super) struct Fusion {
    building: building::Building,
    peers: Mutex<HashMap<EndpointId, Weak<Peer>>>,
    shutdown: CancellationToken,
    selected: SelectedQueue,
    retention: MemberRetention,
    timeout: Duration,
    standby: Arc<StandbyPool>,
}
impl Fusion {
    pub(super) fn candidate(&self, connection: &Connection) -> Candidate {
        self.peer(connection.remote_id()).candidate(
            connection.side().is_server(),
            self.shutdown.clone(),
            self.retention,
            self.timeout,
            #[cfg(feature = "miocube-test-hooks")]
            None,
        )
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
            superseded: Default::default(),
        }));
        if let Some(previous) = selection.install(&live, Some(&self.selected)) {
            policy.fusion_event(control, MemberFusionEvent::OriginalReplaced { previous });
        }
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
            peer.release(&live);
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
    superseded: std::sync::atomic::AtomicBool,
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
        self.open(StreamKind::Business, priority, false).await
    }

    /// Open a business carrier whose logical ownership is declared after the service header is known.
    #[doc(hidden)]
    pub async fn open_paired_data(&self, priority: i32) -> io::Result<MemberStream> {
        self.open(StreamKind::Business, priority, true).await
    }

    /// Open an auxiliary control stream without occupying a business path slot.
    pub async fn open_business_control(&self) -> io::Result<MemberStream> {
        self.open(StreamKind::BusinessControl, 2, false).await
    }

    /// Open a relay stream on this connection without claiming a business or
    /// maintenance activity lease.
    pub async fn open_relay_bi(&self) -> io::Result<MemberStream> {
        self.open(StreamKind::Relay, 0, false).await
    }

    async fn open(
        &self,
        kind: StreamKind,
        priority: i32,
        defer_business: bool,
    ) -> io::Result<MemberStream> {
        let (send, recv) = kind.open_bi(&self.0.connection, defer_business).await?;
        let opening = OpeningFence::new(&send);
        let mut stream =
            MemberStream::new(opening, send, recv, kind, &self.0.activity, defer_business)?;
        kind.write_prefix(stream.streams().0, priority).await?;
        stream.finish_opening();
        Ok(stream)
    }
    /// Accept a stream before consuming its activity tag. Poll independently
    /// of dispatched services: the next stream can complete a pending pair.
    pub async fn incoming_bi(&self) -> io::Result<IncomingMemberStream> {
        let (send, recv) = self
            .0
            .connection
            .accept_bi()
            .await
            .map_err(io::Error::other)?;
        Ok(IncomingMemberStream {
            opening: OpeningFence::new(&send),
            send,
            recv,
            connection: self.clone(),
        })
    }
}
#[derive(Debug)]
/// An incoming stream whose activity tag has not yet been consumed.
pub struct IncomingMemberStream {
    opening: OpeningFence,
    send: SendStream,
    recv: RecvStream,
    connection: MemberConnection,
}
impl IncomingMemberStream {
    /// Receive the next selected session independently of its dialing direction.
    pub async fn accept(self) -> io::Result<MemberStream> {
        self.accept_with_activity(false).await
    }

    /// Accept before the application classifies the logical business.
    #[doc(hidden)]
    pub async fn accept_unclassified(self) -> io::Result<MemberStream> {
        self.accept_with_activity(true).await
    }

    async fn accept_with_activity(mut self, defer_business: bool) -> io::Result<MemberStream> {
        let kind = StreamKind::dispatched_kind(read_stream_kind(&mut self.recv).await?)?;
        let mut stream = MemberStream::new(
            self.opening,
            self.send,
            self.recv,
            kind,
            &self.connection.0.activity,
            defer_business,
        )?;
        if !defer_business || !matches!(kind, StreamKind::Business | StreamKind::BusinessControl) {
            stream.finish_opening();
        }
        Ok(stream)
    }
}

#[cfg(all(test, with_crypto_provider))]
mod tests {
    use std::{collections::BTreeSet, future::pending};

    use tokio::sync::mpsc;

    use super::*;
    use crate::{
        Endpoint, EndpointAddr, RelayMode, SecretKey,
        endpoint::{
            BeforeConnectOutcome, EndpointAdmission, EndpointHooks, MEMBER_BUILD_LIMIT, presets,
        },
    };

    wasm_bindgen_test::wasm_bindgen_test_configure!(run_in_browser);

    #[derive(Debug)]
    struct HoldDials(mpsc::UnboundedSender<EndpointId>);

    impl EndpointHooks for HoldDials {
        async fn before_connect(&self, remote: &EndpointAddr, _: &[u8]) -> BeforeConnectOutcome {
            self.0.send(remote.id).unwrap();
            pending().await
        }
    }

    #[derive(Debug)]
    struct Deny;

    impl EndpointAdmission for Deny {
        fn is_current(&self, _: &ControlConnection) -> bool {
            false
        }
    }

    impl MemberFusionAdmission for Deny {
        async fn authorize(&self, _: &ControlConnection) -> io::Result<ControlConfirmation> {
            Err(io::ErrorKind::PermissionDenied.into())
        }

        fn is_current(&self, _: &ControlConnection) -> bool {
            false
        }
    }

    #[wasm_bindgen_test::wasm_bindgen_test]
    async fn shared_browser_dials_wait_for_a_different_member_to_leave() {
        let budget = Duration::from_secs(5);
        time::timeout(budget, async {
            let (started, mut starts) = mpsc::unbounded_channel();
            // Browsers need a transport installed; the hook holds every dial
            // before route resolution, so no remote relay service is needed.
            let relay = RelayMode::custom(["http://127.0.0.1:9".parse().unwrap()]);
            let (endpoint, members) = Endpoint::builder(presets::Minimal)
                .relay_mode(relay)
                .hooks(HoldDials(started))
                .restricted(Deny)
                .admission_timeout(budget)
                .bind_with_member_fusion(b"test/member-building", Deny, budget)
                .await
                .unwrap();
            let address = |i| EndpointAddr::new(SecretKey::from_bytes(&[i as u8; 32]).public());
            let mut background = Vec::new();
            for i in 0..MEMBER_BUILD_LIMIT {
                let mut call = Box::pin(members.connect(address(i)));
                assert!(futures_util::poll!(call.as_mut()).is_pending());
                background.push(call);
            }
            let mut active = BTreeSet::new();
            for _ in 0..MEMBER_BUILD_LIMIT {
                assert!(active.insert(starts.recv().await.unwrap()));
            }
            assert_eq!(
                active,
                (0..MEMBER_BUILD_LIMIT).map(|i| address(i).id).collect()
            );

            let mut duplicate =
                Box::pin(members.connect_with_relay_candidates(
                    address(MEMBER_BUILD_LIMIT - 1),
                    streams::empty(),
                ));
            let mut foreground = Box::pin(
                members
                    .connect_with_relay_candidates(address(MEMBER_BUILD_LIMIT), streams::empty()),
            );
            assert!(futures_util::poll!(duplicate.as_mut()).is_pending());
            assert!(futures_util::poll!(foreground.as_mut()).is_pending());
            assert!(
                time::timeout(Duration::from_millis(20), starts.recv())
                    .await
                    .is_err()
            );

            drop(background.pop().unwrap());
            assert!(
                time::timeout(Duration::from_millis(20), starts.recv())
                    .await
                    .is_err()
            );
            drop(duplicate);
            assert_eq!(starts.recv().await, Some(address(MEMBER_BUILD_LIMIT).id));

            drop((foreground, background));
            members.close().await;
            endpoint.close().await;
        })
        .await
        .expect("member dial did not reach the pre-connect hook");
    }
}

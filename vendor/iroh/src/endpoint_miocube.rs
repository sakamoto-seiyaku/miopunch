//! MioCube endpoint extensions.

use super::*;

/// MioCube-only builder state, kept separate from upstream endpoint options.
#[derive(Debug, Default)]
pub(super) struct BuilderExt {
    pub(super) relay_resource_policy: RelayResourcePolicy,
    pub(super) admission: Option<Arc<dyn restricted::DynEndpointAdmission>>,
    pub(super) restricted_data_custom_transports: Option<Vec<u64>>,
    pub(super) member_standby_recycle_grace: Option<std::time::Duration>,
    #[cfg(feature = "miocube-test-hooks")]
    pub(super) suppress_member_direct_announcements: bool,
    pub(super) connection_path_selector: Option<Arc<dyn ConnectionPathSelector>>,
    pub(super) path_selector_explicit: bool,
    pub(super) observation_servers: Option<RelayMap>,
}

/// Maximum different peers actively constructing member paths on one endpoint.
pub const MEMBER_BUILD_LIMIT: usize = 8;

#[cfg(all(not(wasm_browser), feature = "miocube-test-hooks"))]
#[doc(hidden)]
pub use super::member_fusion::commit_fixture::{PathCommitPause, PathCommitPoint};
#[cfg(not(wasm_browser))]
pub use super::member_fusion::{
    IncomingMemberStream, MemberAcquisition, MemberConnection, MemberDialOptions, MemberDialSource,
    MemberDirectCandidate, MemberDirectPaths, MemberFusionAdmission, MemberFusionBuilder,
    MemberFusionEndpoint, MemberFusionEvent, MemberPunching, MemberRepairContacts, MemberRetention,
    MemberStream, MemberStreamLease, MemberUdpConfig, MemberUdpPlan, MemberUdpTraversalReport,
};
#[cfg(wasm_browser)]
pub use super::member_fusion::{
    IncomingMemberStream, MemberConnection, MemberFusionAdmission, MemberFusionEndpoint,
    MemberFusionEvent, MemberRetention, MemberStream, MemberStreamLease,
};

#[cfg(all(not(wasm_browser), feature = "miocube-test-hooks"))]
#[doc(hidden)]
pub async fn test_relay_send_isolation(
    healthy_url: RelayUrl,
    tls_config: rustls::ClientConfig,
) -> std::io::Result<()> {
    crate::socket::transports::RelayTransport::test_relay_send_isolation(healthy_url, tls_config)
        .await
}

#[doc(hidden)]
pub use super::restricted::{
    AdmissionOutcome, ControlAccepting, ControlConfirmation, ControlConnecting, ControlConnection,
    ControlExchange, ControlHandle, ControlMessageFormat, DataCandidatePath, DataPathPermit,
    EndpointAdmission, RestrictedAccepting, RestrictedBuilder, RestrictedConnecting,
    RestrictedEndpoint, RestrictedIncoming, UdpCandidatePath, WeakControlConnection,
};
pub use noq::PathProbe;
pub use noq::StreamControl;

#[cfg(not(wasm_browser))]
pub use crate::socket::transports::{LocalSocketBinding, LocalSocketId};
#[cfg(not(wasm_browser))]
pub use crate::socket::{
    UdpDatagramSendError, UdpListenerReport, UdpSocketPathLease, UdpTraversalLease,
    UdpTraversalPacket, UdpTraversalSender,
};

/// Independent relay and address-observation permission at resource access.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RelayResourceUse {
    /// Encrypted endpoint packets via the relay actor.
    DataRelay,
    /// Address-observation and relay reachability probes.
    Observation,
    /// A private control-message carrier's auxiliary facility.
    Signaling,
    /// An auxiliary candidate/address lookup facility.
    Lookup,
}

/// Startup policy. It is deliberately independent of RelayMap, which lists
/// preferred relays rather than restricting routes learned from peers.
pub use iroh_relay::{ObservationDialAddresses, ObservationFamily};

/// Startup permissions and observation destinations for an endpoint.
#[derive(Clone)]
pub struct RelayResourcePolicy {
    filter: Arc<dyn Fn(&RelayUrl, RelayResourceUse) -> bool + Send + Sync>,
    custom_filter: Arc<dyn Fn(&iroh_base::CustomAddr) -> bool + Send + Sync>,
    pub(crate) independent_uses: bool,
    observation_addresses: Arc<dyn Fn(&RelayUrl) -> ObservationDialAddresses + Send + Sync>,
    signaling_priority: Arc<dyn Fn(&RelayUrl) -> Option<usize> + Send + Sync>,
    udp_stun_observers: Arc<dyn Fn() -> Vec<RelayUrl> + Send + Sync>,
}

impl std::fmt::Debug for RelayResourcePolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RelayResourcePolicy(..)")
    }
}

impl Default for RelayResourcePolicy {
    fn default() -> Self {
        Self {
            filter: Arc::new(|_, _| true),
            custom_filter: Arc::new(|_| true),
            independent_uses: false,
            observation_addresses: Arc::new(|_| Default::default()),
            signaling_priority: Arc::new(|_| None),
            udp_stun_observers: Arc::new(Vec::new),
        }
    }
}

impl RelayResourcePolicy {
    /// Called with the resource ultimately used, regardless of candidate source.
    pub fn new(
        policy: impl Fn(&RelayUrl, RelayResourceUse) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            filter: Arc::new(policy),
            custom_filter: Arc::new(|_| true),
            independent_uses: true,
            observation_addresses: Arc::new(|_| Default::default()),
            signaling_priority: Arc::new(|_| None),
            udp_stun_observers: Arc::new(Vec::new),
        }
    }

    /// Configured `stun://` UDP observation resources in policy priority order.
    ///
    /// Supplying this lets startup and periodic main-socket observation run
    /// disposable canary egress scouting and coherent-cluster STUN pinning
    /// before overseas QAD probes can pin transparent proxy/TPROXY ports.
    pub fn with_udp_stun_observers(
        mut self,
        observers: impl Fn() -> Vec<RelayUrl> + Send + Sync + 'static,
    ) -> Self {
        self.udp_stun_observers = Arc::new(observers);
        self
    }

    pub(crate) fn udp_stun_observers(&self) -> Vec<RelayUrl> {
        let observers = (self.udp_stun_observers)();
        observers
            .into_iter()
            .filter(|url| self.allows(url, RelayResourceUse::Observation))
            .collect()
    }

    /// Optional signaling priority group rank for Home Relay selection.
    ///
    /// Lower group numbers take strict precedence over higher groups; relays
    /// sharing the same group (e.g. a multi-region official pool) compete by
    /// RTT with standard hysteresis. Returning `None` ranks after all explicit
    /// groups while preserving pure-RTT behavior when every relay returns `None`.
    pub fn with_signaling_priority(
        mut self,
        priority: impl Fn(&RelayUrl) -> Option<usize> + Send + Sync + 'static,
    ) -> Self {
        self.signaling_priority = Arc::new(priority);
        self
    }

    /// Configured signaling priority group rank for this relay URL, if any.
    pub(crate) fn signaling_priority(&self, url: &RelayUrl) -> Option<usize> {
        (self.signaling_priority)(url)
    }

    /// Per-family dial destinations for observations only. Empty values use DNS.
    pub fn with_observation_addresses(
        mut self,
        addresses: impl Fn(&RelayUrl) -> ObservationDialAddresses + Send + Sync + 'static,
    ) -> Self {
        self.observation_addresses = Arc::new(addresses);
        self
    }

    /// Configured per-family destinations for this observation origin.
    pub fn observation_addresses(&self, url: &RelayUrl) -> ObservationDialAddresses {
        (self.observation_addresses)(url)
    }

    pub(crate) fn allows(&self, url: &RelayUrl, usage: RelayResourceUse) -> bool {
        (self.filter)(url, usage)
    }

    /// Qualify the actual custom peer address independently of auxiliary
    /// facilities. Applies to explicit, learned and lookup-supplied candidates.
    pub fn with_custom_addresses(
        mut self,
        policy: impl Fn(&iroh_base::CustomAddr) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.custom_filter = Arc::new(policy);
        self
    }

    /// Whether a custom peer address is locally permitted. Custom transports
    /// also use this before allocating an optional public gateway route.
    pub fn allows_custom(&self, address: &iroh_base::CustomAddr) -> bool {
        (self.custom_filter)(address)
    }
}

impl Builder {
    /// Apply a startup resource policy to actual relay/observation access.
    pub fn relay_resource_policy(mut self, policy: RelayResourcePolicy) -> Self {
        self.miocube.relay_resource_policy = policy;
        self
    }

    /// Selects a congestion controller while retaining the other QUIC transport settings.
    pub fn congestion_control(mut self, control: CongestionControl) -> Self {
        self.transport_config = self.transport_config.with_congestion_control(control);
        self
    }

    /// Sets the active remote CID pool size while retaining other QUIC settings.
    ///
    /// Supports two through five CIDs per path. Multipath path limits are unchanged.
    pub fn active_connection_id_limit(mut self, limit: u32) -> Self {
        self.transport_config = self.transport_config.with_active_connection_id_limit(limit);
        self
    }

    /// Further narrow custom data carriers after explicit restricted admission.
    ///
    /// This intersects the policy's permitted custom transport IDs; it cannot
    /// grant admission or widen a path permit. IP and relay qualification still
    /// apply normally. The option applies to restricted and member fusion
    /// builders; ordinary endpoint behavior is unchanged.
    pub fn restricted_data_custom_transports(mut self, allowed: Vec<u64>) -> Self {
        self.miocube.restricted_data_custom_transports = Some(allowed);
        self
    }

    /// Configures the idle grace period before a shared member session recycles
    /// an unused secondary direct custom (TCP) path while a healthy native UDP
    /// path is primary. Defaults to 30 seconds.
    pub fn member_standby_recycle_grace(mut self, grace: std::time::Duration) -> Self {
        self.miocube.member_standby_recycle_grace = Some(grace);
        self
    }

    /// Select an endpoint whose authenticated control phase precedes business delivery.
    ///
    /// Configure keys, transports, ALPNs and ordinary hooks on this builder first.
    /// The returned builder binds a [`RestrictedEndpoint`], which does not expose
    /// an ordinary endpoint or early-data handles. The original [`Builder::bind`]
    /// remains available to ordinary consumers.
    pub fn restricted(mut self, admission: impl EndpointAdmission + 'static) -> RestrictedBuilder {
        self.miocube.admission = Some(Arc::new(admission));
        RestrictedBuilder::new(self)
    }

    /// Select restricted admission using an existing application control protocol.
    ///
    /// Unlike [`Self::restricted`], this does not add a library preface or ready
    /// frame. The policy exchanges bounded messages through [`ControlExchange`]
    /// and returns a per-attempt [`ControlConfirmation`] with its decision. For
    /// business scope this confirmation runs after the admission/path checks and
    /// ordinary handshake hooks, before the original Connection is handed off.
    /// Missing confirmation rejects; cancellation or an earlier hook rejection
    /// drops the owned confirmation and its protocol resources.
    ///
    /// The capability restrictions, original deadline, cancellation and path
    /// qualification remain identical. Raw streams and ordinary endpoint or
    /// connection conversions are never exposed by the control interface.
    pub fn restricted_application(
        mut self,
        admission: impl EndpointAdmission + 'static,
    ) -> RestrictedBuilder {
        self.miocube.admission = Some(restricted::application_policy(admission));
        RestrictedBuilder::new(self)
    }

    /// Opt into native member fusion with the application's authorization policy.
    ///
    /// The specified ALPN is the only protocol on this endpoint. The endpoint
    /// shares the admitted connection and releases streams after an allowed
    /// data path and a common connection have been confirmed by both peers.
    /// Use the member admission policy for authorization because ordinary
    /// post-handshake hooks expose unrestricted I/O during setup.
    #[cfg(not(wasm_browser))]
    pub fn member_fusion(
        self,
        alpn: &[u8],
        admission: impl MemberFusionAdmission + 'static,
    ) -> MemberFusionBuilder {
        MemberFusionBuilder::new(self, alpn, admission)
    }

    /// Sets QAD address-observation servers independently of data relays.
    /// An empty map disables QAD observation. When unset, configured data relays
    /// remain the observation servers for compatibility with existing callers.
    /// Combining both maps requires an explicit [`Builder::relay_resource_policy`]
    /// which independently qualifies each use. Without it, bind returns
    /// [`BindError::InvalidTransportConfig`].
    pub fn observation_servers(mut self, servers: RelayMap) -> Self {
        self.miocube.observation_servers = Some(servers);
        self
    }

    /// Isolate enhanced direct traversal while retaining the ordinary offer's
    /// capability bit and the actual TCP listener and observation binding.
    #[cfg(feature = "miocube-test-hooks")]
    pub fn test_suppress_member_direct_announcements(mut self) -> Self {
        self.miocube.suppress_member_direct_announcements = true;
        self
    }

    /// Selects paths separately for each original connection. The callback sees
    /// only that connection's currently qualified paths; its result grants no
    /// additional transport, association or physical socket permission.
    ///
    /// This replaces any previous selector registration. Peer/bootstrap hints
    /// retain iroh's built-in policy and never call this selector.
    #[cfg(feature = "unstable-custom-transports")]
    pub fn connection_path_selector(mut self, selector: Arc<dyn ConnectionPathSelector>) -> Self {
        self.path_selector = Arc::new(BiasedRttPathSelector::default());
        self.miocube.connection_path_selector = Some(selector);
        self.miocube.path_selector_explicit = true;
        self
    }

    /// Installs a connection-scoped product default unless either selector
    /// entry point has already been explicitly configured.
    #[cfg(feature = "unstable-custom-transports")]
    pub fn default_connection_path_selector(
        mut self,
        selector: Arc<dyn ConnectionPathSelector>,
    ) -> Self {
        if !self.miocube.path_selector_explicit {
            self.path_selector = Arc::new(BiasedRttPathSelector::default());
            self.miocube.connection_path_selector = Some(selector);
        }
        self
    }

    /// Installs a product default without overriding an explicitly configured
    /// advanced selector. Existing resource and per-connection gates still apply.
    #[cfg(feature = "unstable-custom-transports")]
    pub fn default_path_selector(mut self, selector: Arc<dyn PathSelector>) -> Self {
        if !self.miocube.path_selector_explicit {
            self.path_selector = selector;
            self.miocube.connection_path_selector = None;
        }
        self
    }
}

impl Endpoint {
    /// Test-only hook: make the next explicit data-path open on this restricted
    /// connection return the same transient path-ID result as noq exhaustion.
    /// The following attempt uses the real QUIC and UDP data path.
    #[cfg(feature = "miocube-test-hooks")]
    #[doc(hidden)]
    pub async fn test_force_path_id_retry_once(
        &self,
        connection: &connection::Connection,
    ) -> std::io::Result<()> {
        self.inner
            .test_force_path_id_retry_once(connection.remote_id(), connection.stable_id())
            .await
    }

    /// Test-only hook that simulates a peer reopening a custom QUIC path
    /// while the other side has already committed to data-only traffic.
    #[cfg(feature = "miocube-test-hooks")]
    #[doc(hidden)]
    pub async fn test_reopen_control_path(
        &self,
        connection: &connection::Connection,
        remote: iroh_base::CustomAddr,
    ) -> std::io::Result<()> {
        self.inner
            .test_reopen_control_path(connection.remote_id(), connection.stable_id(), remote)
            .await
    }

    /// Test-only request for a custom path after ordinary admission.
    #[cfg(feature = "miocube-test-hooks")]
    #[doc(hidden)]
    pub async fn test_open_admitted_custom_path(
        &self,
        connection: &connection::Connection,
        remote: iroh_base::CustomAddr,
    ) -> std::io::Result<()> {
        self.inner
            .test_open_admitted_custom_path(connection.remote_id(), connection.stable_id(), remote)
            .await
    }

    /// Validate a known, permitted data carrier on this original admitted
    /// connection. Admission and resource gates remain in force, and the caller
    /// observes actual establishment through `Connection::paths`. A closed
    /// connection is terminal; this operation never dials a replacement.
    pub async fn open_data_transport_path(
        &self,
        connection: &connection::Connection,
        remote: iroh_base::TransportAddr,
    ) -> std::io::Result<()> {
        self.inner
            .open_admitted_data_path(connection.remote_id(), connection.stable_id(), remote)
            .await
    }

    /// Retain an already established custom path after its connection-owned
    /// transport lease confirms a fresh QUIC ACK and current qualification.
    /// This never opens a path or another connection. Pending carriers remain
    /// validation-only even if every previous ordinary path is unavailable.
    pub async fn retain_data_transport_path(
        &self,
        connection: &connection::Connection,
        remote: iroh_base::CustomAddr,
    ) -> std::io::Result<()> {
        self.inner
            .retain_admitted_data_path(connection.remote_id(), connection.stable_id(), remote)
            .await
    }

    /// Seal an exact, established connection-owned data route while admission
    /// still withholds the normal handle. The transport must already hold a
    /// fresh QUIC ACK and current qualification for this original connection.
    /// Private confirmation then uses this route; final admission rechecks its
    /// qualification and preserves only this exact custom address.
    pub async fn retain_control_data_transport_path(
        &self,
        connection: &connection::Connection,
        remote: iroh_base::CustomAddr,
    ) -> std::io::Result<()> {
        self.inner
            .retain_control_data_path(connection.remote_id(), connection.stable_id(), remote)
            .await
    }

    /// Actual packet policy entries, retirement checks, and unique retired addresses.
    #[cfg(feature = "miocube-test-hooks")]
    #[doc(hidden)]
    pub async fn test_retirement_filter_work(
        &self,
        connection: &connection::Connection,
    ) -> std::io::Result<[u64; 3]> {
        self.inner
            .test_retirement_filter_work(connection.remote_id(), connection.stable_id())
            .await
    }

    /// Owned-fixture packet fault on one original connection. Address learning
    /// may continue, but neither old nor newly learned paths bypass this mask.
    #[cfg(feature = "miocube-test-hooks")]
    #[doc(hidden)]
    pub async fn test_limit_transport_paths(
        &self,
        connection: &connection::Connection,
        allowed: Vec<iroh_base::TransportAddr>,
    ) -> std::io::Result<()> {
        self.inner
            .test_limit_transport_paths(connection.remote_id(), connection.stable_id(), allowed)
            .await
    }

    /// Start validating a known UDP address on an existing authenticated
    /// connection. The dialing side opens the path; callers must observe an
    /// established IP path before allowing ordinary traffic. Also available on
    /// an admitted connection while it remains alive.
    pub async fn open_data_path(
        &self,
        connection: &connection::Connection,
        remote: SocketAddr,
    ) -> std::io::Result<()> {
        self.inner
            .open_data_path(connection.remote_id(), connection.stable_id(), remote)
            .await
    }

    /// Send a small non-QUIC UDP datagram from this endpoint's actual QUIC socket.
    ///
    /// The connection must still be in its authenticated, restricted control
    /// phase. Callers supply an authorized peer candidate; this only opens a
    /// local NAT mapping and does not establish a QUIC path or grant data use.
    #[cfg(not(wasm_browser))]
    pub async fn prime_udp_path(
        &self,
        connection: &connection::Connection,
        remote: SocketAddr,
    ) -> std::io::Result<()> {
        self.inner
            .prime_udp_path(connection.remote_id(), connection.stable_id(), remote)
            .await
    }

    /// Test-only unsupported TTL metadata on raw traversal datagrams.
    #[cfg(all(not(wasm_browser), feature = "miocube-test-hooks"))]
    #[doc(hidden)]
    pub async fn test_force_traversal_ttl_unavailable(&self) {
        self.inner.test_force_traversal_ttl_unavailable().await;
    }

    /// Test-only snapshot of the QAD observation `RelayMap`.
    #[cfg(all(not(wasm_browser), feature = "miocube-test-hooks"))]
    #[doc(hidden)]
    pub fn test_observation_servers(&self) -> RelayMap {
        self.inner.test_observation_servers()
    }

    /// Register a bounded raw traversal round on this authenticated connection.
    /// The lease receives on and sends from the Endpoint's existing UDP socket.
    #[cfg(not(wasm_browser))]
    pub async fn register_udp_traversal(
        &self,
        connection: &connection::Connection,
        round: [u8; 16],
    ) -> std::io::Result<crate::socket::UdpTraversalLease> {
        self.inner
            .register_udp_traversal(connection.remote_id(), connection.stable_id(), round)
            .await
    }

    /// Validate a UDP path using a retained physical binding of this original connection.
    #[cfg(not(wasm_browser))]
    pub async fn open_data_path_from(
        &self,
        connection: &connection::Connection,
        local: crate::socket::transports::LocalSocketBinding,
        remote: SocketAddr,
    ) -> std::io::Result<()> {
        self.inner
            .open_data_path_from(
                connection.remote_id(),
                connection.stable_id(),
                remote,
                Some(local),
            )
            .await
    }

    /// Open a further custom control path while a connection remains in its
    /// restricted phase. A data connection rejects this before touching QUIC.
    pub async fn open_control_path(
        &self,
        connection: &connection::Connection,
        remote: iroh_base::CustomAddr,
    ) -> std::io::Result<()> {
        self.inner
            .open_control_path(connection.remote_id(), connection.stable_id(), remote)
            .await
    }

    /// Validate an explicitly permitted relay data candidate while retaining
    /// this authenticated, restricted control connection. No new connection is
    /// dialed, and normal data remains gated until the node's hook completes.
    pub async fn open_control_relay_path(
        &self,
        connection: &connection::Connection,
        remote: RelayUrl,
    ) -> std::io::Result<()> {
        self.inner
            .open_control_relay_path(connection.remote_id(), connection.stable_id(), remote)
            .await
    }

    /// Retire a failed custom candidate on this original restricted connection.
    /// Pending paths and queued packets are included; later admission cannot
    /// revive this candidate. Other connections and candidates are unaffected.
    pub async fn retire_control_path(
        &self,
        connection: &connection::Connection,
        remote: iroh_base::CustomAddr,
    ) -> std::io::Result<()> {
        self.inner
            .retire_control_path(connection.remote_id(), connection.stable_id(), remote)
            .await
    }

    /// Narrow an already-owned ordinary connection for bounded control/path work.
    /// This grants no new authorization and provides no conversion back.
    pub fn control_handle(&self, connection: &Connection) -> ControlHandle {
        ControlHandle::narrow(self, connection)
    }

    /// Permanently disallow custom control paths on this connection, after a
    /// data path has been established. This installs a packet admission rule
    /// before closing the old paths, including for queued transmits and new
    /// remote path attempts.
    pub async fn commit_data_path(
        &self,
        connection: &connection::Connection,
    ) -> std::io::Result<()> {
        self.inner
            .commit_data_path(connection.remote_id(), connection.stable_id())
            .await
    }

    /// Explicit custom carrier candidates. These are not automatically
    /// published by address lookup; callers must apply carrier disclosure policy.
    #[cfg(feature = "unstable-custom-transports")]
    pub fn custom_addrs(&self) -> Vec<iroh_base::CustomAddr> {
        self.inner
            .local_addr()
            .into_iter()
            .filter_map(|addr| match addr {
                crate::socket::transports::Addr::Custom(addr) => Some(addr),
                _ => None,
            })
            .collect()
    }

    /// Watches QAD observations of this endpoint's actual UDP socket.
    /// The advertised direct addresses remain available through [`Self::addr`].
    pub fn udp_observation(&self) -> impl Watcher<Value = UdpObservation> + use<> {
        self.inner.udp_observation()
    }

    /// Complete a bounded RFC 8489 Binding transaction through this endpoint's
    /// actual primary IPv4 UDP transport. The configured resource policy must
    /// allow Observation for the `stun://` origin. QAD remains separate.
    #[cfg(not(wasm_browser))]
    pub async fn observe_udp_stun(
        &self,
        observer: &RelayUrl,
    ) -> std::io::Result<UdpStunObservation> {
        self.inner.observe_udp_stun(observer).await
    }

    /// Execute a single RFC 9114 HTTP/3 request/response exchange over this
    /// endpoint's main UDP data socket (same local UDP port as hole punching).
    #[cfg(not(wasm_browser))]
    pub async fn exchange_main_socket_h3(
        &self,
        remote: std::net::SocketAddr,
        server_name: &str,
        request_frame: &[u8],
        tls_config: std::sync::Arc<rustls::ClientConfig>,
        timeout: std::time::Duration,
    ) -> std::io::Result<crate::endpoint::MainSocketH3Response> {
        self.inner
            .exchange_main_socket_h3(remote, server_name, request_frame, tls_config, timeout)
            .await
    }

    /// Publishes primary-socket UDP address observations (e.g. HTTP/3 over this
    /// endpoint's main UDP socket) into `udp_observation` and `direct_addrs`,
    /// preserving any existing observation on the other IP family.
    #[cfg(not(wasm_browser))]
    pub async fn publish_main_socket_observation(
        &self,
        ipv4: Option<std::net::SocketAddrV4>,
        ipv6: Option<std::net::SocketAddrV6>,
        mapping_varies_by_dest_ipv4: Option<bool>,
        mapping_varies_by_dest_ipv6: Option<bool>,
    ) -> bool {
        if self.is_closed() {
            return false;
        }
        self.inner
            .publish_main_socket_observation(
                ipv4,
                ipv6,
                mapping_varies_by_dest_ipv4,
                mapping_varies_by_dest_ipv6,
            )
            .await
    }

    /// Returns whether the host has a running non-tunnel global (`Public`) IPv6 interface
    /// suitable for public WAN IPv6 observation on a wildcard socket.
    #[cfg(not(wasm_browser))]
    pub fn has_wan_ipv6_observation_interface(&self) -> bool {
        !self.is_closed() && self.inner.has_wan_ipv6_observation_interface()
    }

    /// Scouts disposable canary sockets across `stun_observers` and primes the primary
    /// UDP socket on the fastest coherent direct WAN egress before mixed foreign/domestic
    /// observers touch `<main_port>`.
    #[cfg(not(wasm_browser))]
    pub async fn prime_main_socket_coherent_stun(&self, stun_observers: &[RelayUrl]) {
        if !self.is_closed() {
            self.inner.prime_main_socket_coherent_stun(stun_observers).await;
        }
    }

    /// Atomically replace this endpoint's QAD observation servers, filtered by
    /// the configured [`RelayResourcePolicy`] for observation use.
    ///
    /// Applies even when observation servers were configured explicitly via
    /// [`Builder::observation_servers`]. Does nothing if the endpoint is closed.
    pub async fn replace_observation_servers(&self, servers: crate::RelayMap) {
        if self.is_closed() {
            return;
        }
        self.inner.replace_observation_servers(servers).await;
    }

    /// Resolve an observer using its configured family IP or that family's DNS.
    #[cfg(not(wasm_browser))]
    pub async fn resolve_observation_addr(
        &self,
        observer: &RelayUrl,
        family: ObservationFamily,
        default_port: u16,
    ) -> std::io::Result<std::net::SocketAddr> {
        self.inner
            .resolve_observation_addr(observer, family, default_port)
            .await
    }

    /// Resolve up to two distinct observer addresses for `family` (e.g. Anycast POPs).
    #[cfg(not(wasm_browser))]
    pub async fn resolve_observation_addrs(
        &self,
        observer: &RelayUrl,
        family: ObservationFamily,
        default_port: u16,
    ) -> std::io::Result<Vec<std::net::SocketAddr>> {
        self.inner
            .resolve_observation_addrs(observer, family, default_port)
            .await
    }

    /// Observe the actual UDP binding of the selected family.
    #[cfg(not(wasm_browser))]
    pub async fn observe_udp_stun_for_family(
        &self,
        observer: &RelayUrl,
        family: ObservationFamily,
    ) -> std::io::Result<UdpStunObservation> {
        self.inner
            .observe_udp_stun_for_family(observer, family)
            .await
    }

    /// Collect two independent samples, or one basic candidate, from this family's
    /// actual binding. Per-query limits and the caller's absolute deadline apply.
    #[cfg(not(wasm_browser))]
    pub async fn observe_udp_mapping_round_for_family(
        &self,
        qad: &RelayMap,
        stun: &[RelayUrl],
        family: ObservationFamily,
    ) -> std::io::Result<UdpMappingSequence> {
        self.observe_udp_mapping_round_for_family_until(
            qad,
            stun,
            family,
            tokio::time::Instant::now() + std::time::Duration::from_secs(8),
        )
        .await
    }

    /// Share the caller's unchanged absolute deadline across observer stations.
    #[cfg(not(wasm_browser))]
    pub async fn observe_udp_mapping_round_for_family_until(
        &self,
        qad: &RelayMap,
        stun: &[RelayUrl],
        family: ObservationFamily,
        deadline: tokio::time::Instant,
    ) -> std::io::Result<UdpMappingSequence> {
        self.inner
            .observe_udp_mapping_round_for_family(
                qad,
                stun,
                family,
                &|| {},
                None,
                crate::endpoint::nat_plan::MAX_OBSERVATIONS,
                deadline,
            )
            .await
    }

    /// Acquire ordered STUN reflections from distinct resolved destinations,
    /// using the same actual IPv4 data socket and one supersession scope.
    /// Every origin must be permitted for Observation. No TCP candidate is used.
    #[cfg(not(wasm_browser))]
    pub async fn observe_udp_stun_mapping_sequence(
        &self,
        observers: &[RelayUrl],
    ) -> std::io::Result<UdpMappingSequence> {
        self.inner
            .observe_udp_stun_mapping_sequence(observers, &|| {})
            .await
    }

    /// Observe four configured QAD destinations in sequence using this
    /// endpoint's QUIC UDP socket. The caller must still classify the results,
    /// check freshness and gate any peer-directed probing.
    #[cfg(not(wasm_browser))]
    pub async fn observe_udp_mapping_sequence(
        &self,
        observers: &RelayMap,
    ) -> std::io::Result<UdpMappingSequence> {
        self.inner
            .observe_udp_mapping_sequence(observers, None)
            .await
    }

    /// Race QAD and STUN on the endpoint's sole IPv4 binding. Returns up to
    /// two independent mappings in arrival order, without allocation-order evidence.
    #[cfg(not(wasm_browser))]
    pub async fn observe_udp_mapping_round(
        &self,
        qad: &RelayMap,
        stun: &[RelayUrl],
    ) -> std::io::Result<UdpMappingSequence> {
        self.observe_udp_mapping_round_for_family(qad, stun, ObservationFamily::Ipv4)
            .await
    }

    /// A local generation token for a candidate-only traversal snapshot when
    /// multi-observer classification is unavailable. It is not reachability or
    /// admission proof, and network changes invalidate every copy.
    #[cfg(not(wasm_browser))]
    pub fn udp_observation_generation(&self) -> ObservationValidity {
        self.inner.udp_observation_generation()
    }

    /// Physical socket/network epoch for a bounded traversal lifecycle.
    /// Ordinary QAD report publication does not replace this marker.
    #[cfg(not(wasm_browser))]
    pub fn udp_network_generation(&self) -> ObservationValidity {
        self.inner.udp_network_generation()
    }

    /// Lifetime of work using this actual local interface and source address.
    #[cfg(not(wasm_browser))]
    pub fn binding_network_generation(
        &self,
        binding: SocketAddr,
    ) -> std::io::Result<ObservationValidity> {
        self.inner.binding_network_generation(binding)
    }

    /// Lifetime of the actual source and the route to its observation destination.
    #[cfg(not(wasm_browser))]
    pub fn binding_route_generation(
        &self,
        binding: std::net::SocketAddr,
        destination: std::net::SocketAddr,
    ) -> std::io::Result<ObservationValidity> {
        self.inner.binding_route_generation(binding, destination)
    }

    /// Resolve a configured (potentially unspecified) binding to the actual local
    /// source socket address for `destination`, honoring `physical_egress_preferred`.
    #[cfg(not(wasm_browser))]
    pub fn route_direct_binding(
        &self,
        configured: std::net::SocketAddr,
        destination: std::net::SocketAddr,
    ) -> std::io::Result<std::net::SocketAddr> {
        self.inner.route_direct_binding(configured, destination)
    }

    /// Wait for a network notification while this binding remains current.
    #[cfg(not(wasm_browser))]
    pub async fn wait_network_generation_change(&self, observed: &ObservationValidity) {
        self.inner.wait_network_generation_change(observed).await;
    }

    /// Bounded actual local IPv4 candidates on the primary UDP sockets.
    /// Reflected and configured external addresses are not local candidates.
    #[cfg(not(wasm_browser))]
    pub fn udp_local_ipv4_candidates(&self) -> Vec<SocketAddr> {
        self.inner.udp_local_ipv4_candidates()
    }

    /// Observe the complete local interface snapshot, including link-local addresses.
    #[cfg(not(wasm_browser))]
    pub fn interface_state(&self) -> n0_watcher::Direct<netwatch::interfaces::State> {
        self.inner.interface_state()
    }

    /// Returns the latest local network interface snapshot observed by this [`Endpoint`].
    #[cfg(not(wasm_browser))]
    pub fn interfaces_state(&self) -> netwatch::interfaces::State {
        self.inner.interfaces_state()
    }

    /// Classifies an IP address into the unified three-tier [`crate::AddressScope`] using
    /// this endpoint's live interface snapshot (detecting local virtual tunnel subnets).
    pub fn classify_ip_scope(&self, ip: std::net::IpAddr) -> Option<crate::AddressScope> {
        self.inner.classify_ip_scope(ip)
    }

    /// Sets whether physical uplinks are preferred over third-party system VPN/TUN routes.
    pub fn set_physical_egress_preferred(&self, preferred: bool) {
        self.inner.set_physical_egress_preferred(preferred);
    }

    /// Returns whether physical uplinks are preferred over third-party system VPN/TUN routes.
    pub fn physical_egress_preferred(&self) -> bool {
        self.inner.physical_egress_preferred()
    }

    /// Sets whether home-relay signaling coordination is enabled on this endpoint.
    pub fn set_home_relay_signaling_enabled(&self, enabled: bool) {
        self.inner.set_home_relay_signaling_enabled(enabled);
    }

    /// Returns whether home-relay signaling coordination is enabled on this endpoint.
    pub fn home_relay_signaling_enabled(&self) -> bool {
        self.inner.home_relay_signaling_enabled()
    }
}

impl ConnectOptions {
    /// Scope initial QUIC packets to one explicit route in this target.
    ///
    /// This bypasses the peer-wide mixed bootstrap address without changing
    /// other connections or the generic path selector. The route grants no
    /// identity, membership, facility permission or ordinary data authority;
    /// existing hooks and resource send guards still apply.
    ///
    /// The route must be included in the supplied target. Omission preserves
    /// the existing behavior, including admission-gated sole-custom contact.
    pub fn with_bootstrap_route(mut self, route: TransportAddr) -> Self {
        self.bootstrap_route = Some(route);
        self
    }

    /// Pass local diagnostic identifiers to the pending connection's hooks.
    #[doc(hidden)]
    pub fn with_diagnostic_dial(mut self, attempt: usize, route: usize) -> Self {
        self.attempt.diagnostic_dial = Some((attempt, route));
        self
    }

    /// Pass the caller's existing absolute attempt deadline to the protected
    /// hooks. This does not create a new budget or change the default timeout;
    /// the caller still bounds TLS/setup and each hook uses remaining time.
    pub fn with_caller_deadline(mut self, deadline: n0_future::time::Instant) -> Self {
        self.attempt.caller_deadline = Some(deadline);
        self
    }

    /// Attach application metadata scoped to this outgoing TLS connection.
    /// It is visible to local hooks and is never transmitted to the remote.
    pub fn with_application_context(
        mut self,
        context: std::sync::Arc<dyn std::any::Any + Send + Sync>,
    ) -> Self {
        self.attempt.application_context = Some(context);
        self
    }

    /// Associate one cancellation token with this attempt and its protected
    /// hooks. Cancelling it withdraws this original M, leaving the Endpoint
    /// available. The caller also watches it while dialing/resolving TLS.
    pub fn with_attempt_cancellation(
        mut self,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> Self {
        self.attempt.cancellation = Some(cancellation);
        self
    }
}

/// Validate the explicit route before resolution and preserve the restricted
/// attempt's own sole custom route rather than reusing a peer-wide path.
pub(super) fn control_route(
    endpoint: &Endpoint,
    target: &EndpointAddr,
    options: &ConnectOptions,
) -> Result<Option<iroh_base::CustomAddr>, ConnectWithOptsError> {
    if let Some(route) = &options.bootstrap_route {
        ensure!(
            target.addrs.contains(route)
                && matches!(
                    route,
                    TransportAddr::Ip(_) | TransportAddr::Relay(_) | TransportAddr::Custom(_)
                ),
            ConnectWithOptsError::InvalidBootstrapRoute
        );
    }
    if endpoint.inner.static_config.admission.is_some() {
        match target.addrs.iter().collect::<Vec<_>>().as_slice() {
            [TransportAddr::Custom(route)] => Ok(Some((*route).clone())),
            _ => Ok(None),
        }
    } else {
        Ok(None)
    }
}

/// Resolve an attempt-scoped explicit bootstrap without changing the peer's
/// mapped address or its ordinary path selection.
pub(super) fn bootstrap_destination(
    endpoint: &Endpoint,
    endpoint_id: EndpointId,
    bootstrap_route: Option<&TransportAddr>,
    control_route: Option<&iroh_base::CustomAddr>,
    mapped_addr: SocketAddr,
) -> Result<SocketAddr, ConnectWithOptsError> {
    match bootstrap_route {
        Some(TransportAddr::Ip(address)) => Ok(*address),
        Some(TransportAddr::Relay(url)) => Ok(endpoint.inner.relay_mapped_addr(endpoint_id, url)),
        Some(TransportAddr::Custom(route)) => Ok(endpoint.inner.custom_mapped_addr(route)),
        Some(_) => Err(e!(ConnectWithOptsError::InvalidBootstrapRoute)),
        None => Ok(control_route
            .map(|route| endpoint.inner.custom_mapped_addr(route))
            .unwrap_or(mapped_addr)),
    }
}

/// Bind an explicit relay bootstrap to this connection's sender only.
#[cfg(not(wasm_browser))]
pub(super) fn connect_with_sender(
    endpoint: &noq::Endpoint,
    config: noq::ClientConfig,
    address: SocketAddr,
    server_name: &str,
    route: Option<Arc<crate::socket::transports::RelayBootstrap>>,
) -> Result<noq::Connecting, QuicConnectError> {
    match route {
        Some(route) => {
            let context = crate::socket::transports::ExactRelayBootstrap { address, route };
            endpoint.connect_with_sender_context(config, address, server_name, &context)
        }
        None => endpoint.connect_with(config, address, server_name),
    }
}

/// QAD keeps a compact key share when the configured provider supports it.
#[cfg(not(wasm_browser))]
pub(super) fn qad_tls_config(
    ca_tls_config: &CaTlsConfig,
    crypto_provider: &Arc<rustls::crypto::CryptoProvider>,
) -> Result<rustls::ClientConfig, BindError> {
    let mut qad_provider = (**crypto_provider).clone();
    if let Some(group) = qad_provider
        .kx_groups
        .iter()
        .find(|group| group.name() == rustls::NamedGroup::X25519)
        .copied()
    {
        qad_provider.kx_groups = vec![group];
    }
    ca_tls_config
        .client_config(Arc::new(qad_provider))
        .map_err(|err| e!(BindError::InvalidCaRootConfig, err))
}

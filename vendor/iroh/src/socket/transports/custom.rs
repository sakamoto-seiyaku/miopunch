// The items in this module are exported from [`crate::endpoint::transports`] only if
// the "unstable-custom-transports" feature is enabled
#![cfg_attr(not(feature = "unstable-custom-transports"), allow(unreachable_pub))]

use std::{
    io,
    num::NonZeroUsize,
    sync::Arc,
    task::{Context, Poll},
};

use iroh_base::CustomAddr;

use super::{RecvInfo, Transmit};

/// Custom transport.
///
/// Usually a transport will only deal with a single custom address type, but
/// the signature allows for dealing with multiple custom address types.
///
/// A transport is a factory for custom endpoints. Whenever an iroh endpoint is
/// created using [crate::endpoint::Builder::bind], a new custom endpoint will
/// be created using [CustomTransport::bind].
pub trait CustomTransport: std::fmt::Debug + Send + Sync + 'static {
    /// Bind with the endpoint's local gateway consent. Mapping-capable custom
    /// transports must honor Disabled before discovering or requesting a lease.
    fn bind_with_portmapper_config(
        &self,
        _config: &crate::endpoint::PortmapperConfig,
        _policy: &crate::endpoint::RelayResourcePolicy,
    ) -> io::Result<Box<dyn CustomEndpoint>> {
        self.bind()
    }

    /// Bind under the endpoint's monitor. Subscribe to both interface_state()
    /// and network_activity() for route-only changes. Standalone callers can
    /// continue to use bind_with_portmapper_config.
    fn bind_with_network_monitor(
        &self,
        config: &crate::endpoint::PortmapperConfig,
        policy: &crate::endpoint::RelayResourcePolicy,
        _monitor: &netwatch::netmon::Monitor,
    ) -> io::Result<Box<dyn CustomEndpoint>> {
        self.bind_with_portmapper_config(config, policy)
    }

    /// Auxiliary facility actually used by this carrier. Direct peer transports
    /// have no facility descriptor. Declared facilities are checked before bind
    /// and at every send; transport-address tokens never confer permission.
    fn resource(&self) -> Option<(iroh_base::RelayUrl, crate::endpoint::RelayResourceUse)> {
        None
    }
    /// Create a custom endpoint
    ///
    /// Analogously to [std::net::UdpSocket::bind], this is where the actual
    /// underlying hardware resource is created.
    fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>>;
}

#[derive(Debug)]
pub(super) struct ResourceBoundEndpoint {
    pub(super) inner: Box<dyn CustomEndpoint>,
    pub(super) resource: Option<(iroh_base::RelayUrl, crate::endpoint::RelayResourceUse)>,
    pub(super) policy: crate::endpoint::RelayResourcePolicy,
}

impl CustomEndpoint for ResourceBoundEndpoint {
    fn shutdown_handler(&self) -> Option<Arc<dyn CustomEndpointShutdown>> {
        self.inner.shutdown_handler()
    }

    fn watch_local_addrs(&self) -> n0_watcher::Direct<Vec<CustomAddr>> {
        self.inner.watch_local_addrs()
    }

    fn create_sender(&self) -> Arc<dyn CustomSender> {
        Arc::new(ResourceBoundSender {
            inner: self.inner.create_sender(),
            resource: self.resource.clone(),
            policy: self.policy.clone(),
        })
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        recv_infos: &mut [RecvInfo],
    ) -> Poll<io::Result<usize>> {
        self.inner.poll_recv(cx, bufs, metas, recv_infos)
    }

    fn max_transmit_segments(&self) -> NonZeroUsize {
        self.inner.max_transmit_segments()
    }
}

#[derive(Debug)]
struct ResourceBoundSender {
    inner: Arc<dyn CustomSender>,
    resource: Option<(iroh_base::RelayUrl, crate::endpoint::RelayResourceUse)>,
    policy: crate::endpoint::RelayResourcePolicy,
}

impl CustomSender for ResourceBoundSender {
    fn independent_sender(&self) -> Option<Arc<dyn CustomSender>> {
        self.inner.independent_sender().map(|inner| {
            Arc::new(Self {
                inner,
                resource: self.resource.clone(),
                policy: self.policy.clone(),
            }) as Arc<dyn CustomSender>
        })
    }

    fn cancel_pending(&self, remote: &CustomAddr, local: Option<&CustomAddr>) {
        self.inner.cancel_pending(remote, local);
    }

    fn network_changed(&self) {
        self.inner.network_changed();
    }

    fn is_valid_send_addr(&self, addr: &CustomAddr) -> bool {
        self.policy.allows_custom(addr) && self.inner.is_valid_send_addr(addr)
    }

    fn network_path_is_current(
        &self,
        addr: &CustomAddr,
        local_ips: &std::collections::HashSet<std::net::IpAddr>,
    ) -> bool {
        self.inner.network_path_is_current(addr, local_ips)
    }

    fn can_bootstrap_connection(&self, addr: &CustomAddr) -> bool {
        self.is_valid_send_addr(addr) && self.inner.can_bootstrap_connection(addr)
    }

    fn path_qualification(
        &self,
        addr: &CustomAddr,
        connection_id: usize,
    ) -> CustomPathQualification {
        let qualification = self.inner.path_qualification(addr, connection_id);
        // Leave legacy send errors to poll_send. A denied guarded path must
        // stay guarded even when the carrier or resource disappears.
        if qualification != CustomPathQualification::Unguarded && !self.policy.allows_custom(addr) {
            CustomPathQualification::Forbidden
        } else {
            qualification
        }
    }

    fn mapping_created(&self, addr: &CustomAddr, retire: Box<dyn FnOnce() + Send + Sync>) {
        self.inner.mapping_created(addr, retire);
    }

    fn path_associated(&self, addr: &CustomAddr) {
        self.inner.path_associated(addr);
    }

    fn path_abandoned(&self, addr: &CustomAddr) {
        self.inner.path_abandoned(addr);
    }

    fn poll_send(
        &self,
        cx: &mut Context,
        dst: &CustomAddr,
        src: Option<&CustomAddr>,
        transmit: &Transmit<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.policy.allows_custom(dst)
            || self
                .resource
                .as_ref()
                .is_some_and(|(url, usage)| !self.policy.allows(url, *usage))
        {
            self.inner.cancel_pending(dst, src);
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "custom transport resource or peer address is forbidden",
            )));
        }
        self.inner.poll_send(cx, dst, src, transmit)
    }
}

/// Custom endpoint created by a [CustomTransport].
///
/// An endpoint has a local address (or multiple local addresses), can receive
/// packets, and can create senders to send packets.
pub trait CustomEndpoint: std::fmt::Debug + Send + Sync + 'static {
    /// Optional owned-resource cleanup, called after QUIC has drained and before
    /// actors are cancelled. The endpoint bounds each handler to one second.
    fn shutdown_handler(&self) -> Option<Arc<dyn CustomEndpointShutdown>> {
        None
    }
    /// A watcher for local addresses for this custom endpoint.
    fn watch_local_addrs(&self) -> n0_watcher::Direct<Vec<CustomAddr>>;
    /// Create a custom sender for this custom endpoint.
    fn create_sender(&self) -> Arc<dyn CustomSender>;
    /// poll receiving a packet on this custom endpoint.
    ///
    /// This will be called with `bufs`, `metas` and `recv_infos` of the same length.
    /// It is acceptable to panic if this is not the case.
    ///
    /// The maximum length of the slices is [`noq_udp::BATCH_SIZE`].
    /// It is acceptable to panic if this is exceeded.
    ///
    /// On success, all three slices must be filled up to the returned length,
    /// and the returned length must be less than or equal to the length of the slices.
    ///
    /// It does not make much sense to return addresses unrelated to this transport.
    ///
    /// For each filled slot, write a [`RecvInfo::new`] carrying the remote
    /// custom address and, if the transport can identify it, the local custom
    /// address that received the packet. The latter surfaces via
    /// [`crate::endpoint::Incoming::local_addr`].
    fn poll_recv(
        &mut self,
        cx: &mut Context,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        recv_infos: &mut [RecvInfo],
    ) -> Poll<io::Result<usize>>;

    /// Maximum number of segments to transmit (GSO).
    ///
    /// This controls how many datagrams Noq will batch into a single transmit.
    /// The default is 1 (no batching). Custom transports that support batching
    /// can override this to allow more efficient transmission.
    fn max_transmit_segments(&self) -> NonZeroUsize {
        NonZeroUsize::MIN
    }
}

/// Cleanup retained independently from the socket receiver owned by Noq.
pub trait CustomEndpointShutdown: std::fmt::Debug + Send + Sync + 'static {
    /// Attempt to release this endpoint's resources.
    fn close(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
}

impl std::fmt::Display for Box<dyn CustomEndpoint> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CustomTransport")
    }
}

/// Live permission for one custom address on one established connection.
///
/// Ordered for aggregation across senders: an explicit guard overrides an
/// unrelated sender, and a matching carrier can grant its own route even if
/// another instance of the same transport does not own it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(not(feature = "unstable-custom-transports"), allow(dead_code))]
pub enum CustomPathQualification {
    /// No additional restriction. Preserve legacy I/O and terminal errors.
    Unguarded,
    /// No packets, including probes (foreign, unavailable or retired route).
    Forbidden,
    /// Allow validation and acknowledgment probes, never ordinary frames.
    ValidationOnly,
    /// Ordinary data is allowed on a shared carrier, not an exclusive lease.
    QualifiedShared,
    /// Ordinary data is allowed on this connection's exclusive lease.
    QualifiedOwned,
}

impl CustomPathQualification {
    pub(crate) fn permits_path(self) -> bool {
        self != Self::Forbidden
    }

    /// Whether ordinary frames may pass this gate, subject to admission policy.
    pub fn permits_data(self) -> bool {
        matches!(
            self,
            Self::Unguarded | Self::QualifiedShared | Self::QualifiedOwned
        )
    }
}

/// Custom sender
///
/// A sender provides a poll based interface to send packets to custom addresses.
/// It can decide whether it wants to send to a given custom address type.
///
/// This is not enforced at type level, but [CustomSender::poll_send] should
/// only be called with addresses for which [CustomSender::is_valid_send_addr]
/// returns true.
pub trait CustomSender: std::fmt::Debug + Send + Sync + 'static {
    /// Create an independent polling handle when a transport sender is cloned
    /// for another driver (including first-flight routing). Queue-backed
    /// carriers use this to keep capacity reservations and wakers owned by that
    /// driver. Returning `None` retains the existing shared `Arc` behavior.
    fn independent_sender(&self) -> Option<Arc<dyn CustomSender>> {
        None
    }

    /// Release an abandoned readiness wait for this exact remote/local binding.
    /// This synchronous cleanup may run under the QUIC connection lock and must
    /// not re-enter that connection. Cleanup must be idempotent and other
    /// bindings must retain their waits.
    fn cancel_pending(&self, _remote: &CustomAddr, _local: Option<&CustomAddr>) {}

    /// Notify a carrier that local interfaces may have changed. Default custom
    /// transports retain their existing lifecycle and need no explicit refresh.
    fn network_changed(&self) {}

    /// Notify a carrier that an established, authenticated connection path is
    /// now actively referencing `addr`.
    /// Connection-oriented carriers can lift pre-association timeouts once this
    /// authoritative lifecycle signal arrives; `path_abandoned` is guaranteed
    /// to fire once no active connection retains `addr`.
    fn path_associated(&self, _addr: &CustomAddr) {}

    /// Notify a carrier that no active connection retains a path to `addr`.
    /// Connection-oriented carriers can gracefully close their underlying circuit
    /// while keeping the address dialable if needed later.
    fn path_abandoned(&self, _addr: &CustomAddr) {}

    /// Called once per newly interned local or remote address. Only its
    /// owning carrier should retain the callback, invoking it after the route
    /// generation, all associated paths and outstanding sends have drained.
    /// Dropping the callback keeps the legacy endpoint-lifetime mapping.
    fn mapping_created(&self, _addr: &CustomAddr, _retire: Box<dyn FnOnce() + Send + Sync>) {}

    /// True if this sender can send to the given address.
    fn is_valid_send_addr(&self, addr: &CustomAddr) -> bool;
    /// Whether this address can carry unauthenticated initial packets for a new
    /// connection. A connection-owned path must never become a peer-wide dial route.
    fn can_bootstrap_connection(&self, addr: &CustomAddr) -> bool {
        self.is_valid_send_addr(addr)
    }
    /// Evaluate this exact connection and address at the point of use. Return
    /// `Unguarded` for unrelated addresses, but `Forbidden` for an owned
    /// transport ID with no live matching lease. This never grants bootstrap
    /// or replaces the physical sender's address check.
    fn path_qualification(
        &self,
        _addr: &CustomAddr,
        _connection_id: usize,
    ) -> CustomPathQualification {
        CustomPathQualification::Unguarded
    }
    /// Report whether this carrier's actual source survived an interface update.
    /// Carriers with transparent reconnection keep their current path.
    fn network_path_is_current(
        &self,
        _addr: &CustomAddr,
        _local_ips: &std::collections::HashSet<std::net::IpAddr>,
    ) -> bool {
        true
    }
    /// poll sending a packet on this sender.
    ///
    /// This will only be called from iroh with addresses for which [CustomSender::is_valid_send_addr] returns true.
    ///
    /// You should handle invalid addresses by returning an error.
    ///
    /// iroh may drop a transmit for which this returns [`Poll::Pending`] and not poll it again,
    /// so a pending send must only register for a wakeup and must not reserve capacity.
    fn poll_send(
        &self,
        cx: &mut std::task::Context,
        dst: &CustomAddr,
        src: Option<&CustomAddr>,
        transmit: &Transmit<'_>,
    ) -> Poll<io::Result<()>>;
}

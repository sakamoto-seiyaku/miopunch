//! MioCube connection admission and path extensions.

use super::*;

/// Local caller metadata shared by the original attempt and its hooks.
#[derive(Debug, Clone, Default)]
pub(in super::super) struct AttemptOptions {
    pub(in super::super) caller_deadline: Option<Instant>,
    pub(in super::super) incoming_received_at: Option<Instant>,
    pub(in super::super) cancellation: Option<tokio_util::sync::CancellationToken>,
    pub(in super::super) diagnostic_dial: Option<(usize, usize)>,
    pub(in super::super) application_context:
        Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
}

/// A control-only result never passes through an ordinary public future.
#[derive(Debug)]
pub(in super::super) enum RegisteredConnection {
    Business(Connection),
    Control(super::super::ControlConnection),
}

impl RegisteredConnection {
    pub(in super::super) fn into_business(self) -> Result<Connection, ConnectingError> {
        match self {
            Self::Business(connection) => Ok(connection),
            Self::Control(_) => Err(e!(ConnectingError::LocallyRejected)),
        }
    }

    pub(in super::super) fn into_control(
        self,
    ) -> Result<super::super::ControlConnection, ConnectingError> {
        match self {
            Self::Control(connection) => Ok(connection),
            Self::Business(connection) => {
                connection.close(
                    0u32.into(),
                    b"business scope returned to control-only caller",
                );
                Err(e!(ConnectingError::LocallyRejected))
            }
        }
    }
}

/// A dropped protected registration future closes its one original M even
/// when a private stream is still owned elsewhere. Success disarms it.
struct PendingAdmission(Option<NoqWeakConnectionHandle>);
impl PendingAdmission {
    fn disarm(&mut self) {
        self.0.take();
    }
}
impl Drop for PendingAdmission {
    fn drop(&mut self) {
        if let Some(connection) = self.0.take().and_then(|weak| weak.upgrade()) {
            connection.close(0u32.into(), b"member attempt cancelled before release");
        }
    }
}

impl Incoming {
    /// Local receipt time captured when Endpoint::accept yields this attempt.
    /// Preserved across acceptance/retry; it supplies no timeout or permission.
    pub fn received_at(&self) -> Instant {
        self.attempt
            .incoming_received_at
            .expect("incoming receipt time")
    }

    /// Propagate this local caller's existing absolute deadline to the hooks.
    /// No deadline is supplied by default for incoming connections.
    pub fn with_caller_deadline(mut self, deadline: Instant) -> Self {
        self.attempt.caller_deadline = Some(deadline);
        self
    }

    /// Propagate this incoming operation's existing cancellation token to hooks.
    /// This adds no deadline and leaves the default incoming metadata unchanged.
    pub fn with_attempt_cancellation(
        mut self,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> Self {
        self.attempt.cancellation = Some(cancellation);
        self
    }
}

impl Connecting {
    pub(in super::super) async fn into_control(
        mut self,
    ) -> Result<super::super::ControlConnection, ConnectingError> {
        std::future::poll_fn(|cx| self.poll_registered(cx))
            .await?
            .into_control()
    }

    pub(in super::super) fn poll_registered(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<RegisteredConnection, ConnectingError>> {
        self.poll_registered_with(cx, |_, _| {})
    }

    #[cfg(not(wasm_browser))]
    pub(in super::super) async fn with_authenticated_identity(
        mut self,
        mut authenticated: impl FnMut(EndpointId, usize),
    ) -> Result<Connection, ConnectingError> {
        std::future::poll_fn(|cx| self.poll_registered_with(cx, &mut authenticated))
            .await?
            .into_business()
    }

    pub(in super::super) fn poll_registered_with(
        &mut self,
        cx: &mut std::task::Context<'_>,
        authenticated: impl FnOnce(EndpointId, usize),
    ) -> Poll<Result<RegisteredConnection, ConnectingError>> {
        if self.register_with_socket.is_none() {
            let conn = std::task::ready!(self.inner.poll_unpin(cx)?);
            let register = conn_from_noq_conn(conn, &self.ep, self.attempt.clone(), authenticated)?;
            self.register_with_socket = Some(Box::pin(register.err_into()));
        }
        self.register_with_socket.as_mut().unwrap().poll_unpin(cx)
    }
}

impl Accepting {
    /// Original local incoming receipt time, including ALPN classification.
    /// Protocol owners may derive one absolute setup deadline from it.
    pub fn received_at(&self) -> Instant {
        self.attempt
            .incoming_received_at
            .expect("accepting receipt time")
    }

    /// Attach this operation's original absolute deadline before polling the
    /// Accepting future and its framework hooks. Inspecting negotiated ALPN or
    /// handshake data beforehand is permitted and does not run those hooks.
    pub fn with_caller_deadline(mut self, deadline: Instant) -> Self {
        self.attempt.caller_deadline = Some(deadline);
        self
    }

    /// Attach this operation's existing cancellation token before polling the
    /// Accepting future and its framework hooks. No token is supplied by default.
    pub fn with_attempt_cancellation(
        mut self,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> Self {
        self.attempt.cancellation = Some(cancellation);
        self
    }

    pub(in super::super) async fn into_control(
        mut self,
    ) -> Result<super::super::ControlConnection, ConnectingError> {
        std::future::poll_fn(|cx| self.poll_registered(cx))
            .await?
            .into_control()
    }

    pub(in super::super) fn poll_registered(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<RegisteredConnection, ConnectingError>> {
        loop {
            if let Some(fut) = &mut self.register_with_socket {
                return fut.poll_unpin(cx).map_err(Into::into);
            } else {
                let noq_conn = std::task::ready!(self.inner.poll_unpin(cx)?);
                match conn_from_noq_conn(noq_conn, &self.ep, self.attempt.clone(), |_, _| {}) {
                    Err(err) => return Poll::Ready(Err(err)),
                    Ok(fut) => self.register_with_socket = Some(Box::pin(fut.err_into())),
                };
            }
        }
    }
}

impl<T: ConnectionState> Connection<T> {
    pub(in super::super) fn enable_member_control_reserve(&self) {
        self.inner.enable_bi_control_reserve();
    }

    pub(in super::super) fn open_member_bi(&self) -> noq::OpenBi<'_> {
        self.inner.open_member_business()
    }

    pub(in super::super) fn open_member_data(&self, paired: bool) -> noq::OpenBi<'_> {
        if paired {
            self.inner.open_paired_data()
        } else {
            self.inner.open_single_business()
        }
    }

    pub(in super::super) fn open_member_maintenance(&self) -> noq::OpenBi<'_> {
        self.inner.open_member_maintenance()
    }

    #[cfg(not(wasm_browser))]
    pub(in super::super) fn set_nat_traversal_probes_paused(
        &self,
        family: iroh_relay::ObservationFamily,
        paused: bool,
    ) {
        self.inner
            .set_nat_traversal_probes_paused(family == iroh_relay::ObservationFamily::Ipv6, paused);
    }

    #[cfg(all(not(wasm_browser), feature = "miocube-test-hooks"))]
    pub(in super::super) fn nat_traversal_probes_paused(&self, ipv6: bool) -> bool {
        self.inner.nat_traversal_probes_paused(ipv6)
    }

    #[cfg(not(wasm_browser))]
    pub(in super::super) fn retain_nat_mapping(
        &self,
        remote: std::net::SocketAddr,
        local: crate::socket::transports::LocalSocketBinding,
    ) -> noq::RetainedNatMapping {
        self.inner.retain_nat_mapping(
            noq::FourTuple::new(remote, Some(local.local_addr.ip()))
                .with_local_socket(local.id.to_noq()),
        )
    }

    #[cfg(all(not(wasm_browser), feature = "miocube-test-hooks"))]
    pub(in super::super) fn ipv4_nat_traversal_probes_paused(&self) -> bool {
        self.inner.ipv4_nat_traversal_probes_paused()
    }

    /// Close and atomically observe whether the transport was already closed.
    #[doc(hidden)]
    pub fn close_with_previous_reason(
        &self,
        error_code: VarInt,
        reason: &[u8],
    ) -> Option<ConnectionError> {
        self.inner.close_with_previous_reason(error_code, reason)
    }

    /// Packets blocked by this connection's transport path policy.
    pub fn path_filter_stats(&self) -> noq::PathFilterStats {
        self.inner.path_filter_stats()
    }

    pub(in super::super) fn drained(&self) -> impl Future<Output = ()> + Send + 'static {
        self.inner.drained()
    }
}

impl Connection<HandshakeCompleted> {
    #[cfg(all(not(wasm_browser), feature = "miocube-test-hooks"))]
    pub(in super::super) fn commit_gate(
        &self,
    ) -> &super::super::member_fusion::commit_fixture::Gate {
        &self.data.commit_gate
    }

    #[cfg(not(wasm_browser))]
    pub(in super::super) fn hold_member_ip_bootstrap(
        &self,
    ) -> Option<Arc<std::sync::atomic::AtomicBool>> {
        use std::sync::atomic::{AtomicBool, Ordering};

        if !self
            .paths()
            .iter()
            .any(|path| path.id() == PathId::ZERO && path.is_ip())
        {
            return None;
        }
        let bootstrap = self.inner.path(PathId::ZERO)?.remote_address().ok()?;
        let released = Arc::new(AtomicBool::new(false));
        let scope = released.clone();
        self.inner
            .restrict_paths(move |remote| remote == bootstrap || scope.load(Ordering::Acquire));
        Some(released)
    }

    /// Process-local attempt and route identifiers supplied by the caller for
    /// diagnostics. Neither identifier is sent to the peer.
    #[doc(hidden)]
    pub fn diagnostic_dial(&self) -> Option<(usize, usize)> {
        self.data.attempt.diagnostic_dial
    }

    /// Returns the local application context for this outgoing connection.
    pub fn application_context<T: std::any::Any + Send + Sync>(&self) -> Option<&T> {
        self.data
            .attempt
            .application_context
            .as_deref()?
            .downcast_ref()
    }

    /// Cancellation for this individual original attempt, when supplied.
    /// A retained data actor watches this token and current qualification; it
    /// does not use the setup deadline as its lifetime.
    pub fn attempt_cancellation(&self) -> Option<tokio_util::sync::CancellationToken> {
        self.data.attempt.cancellation.clone()
    }

    /// The original local caller deadline, if explicitly provided. Protected
    /// hooks share it without refreshing it; an admitted data actor does not
    /// expire merely because its setup deadline has passed.
    pub fn caller_deadline(&self) -> Option<Instant> {
        self.data.attempt.caller_deadline
    }

    /// Test-only observation of candidates released to QNT on this connection.
    #[cfg(feature = "miocube-test-hooks")]
    #[doc(hidden)]
    pub fn test_local_qnt_candidate_count(&self) -> usize {
        self.inner
            .get_local_nat_traversal_addresses()
            .map(|addrs| addrs.len())
            .unwrap_or(0)
    }

    #[cfg(feature = "miocube-test-hooks")]
    pub(in super::super) fn remote_qnt_candidates(&self) -> std::io::Result<Vec<SocketAddr>> {
        self.inner
            .get_remote_nat_traversal_addresses()
            .map_err(std::io::Error::other)
    }

    /// Returns whether any open path uses this custom transport ID.
    ///
    /// Paths already closed in QUIC are excluded even if their path event has
    /// not yet been published.
    pub fn has_open_custom_path(&self, transport_id: u64) -> bool {
        self.data
            .paths
            .has_open_custom_path(&self.inner, transport_id)
    }

    #[cfg(feature = "miocube-test-hooks")]
    pub(in super::super) fn test_suppress_path_acks(
        &self,
        id: PathId,
        suppressed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        self.inner.test_suppress_path_acks(id, suppressed);
    }

    #[cfg(feature = "miocube-test-hooks")]
    pub(in super::super) fn test_suppress_remote_acks(
        &self,
        remote: SocketAddr,
        suppressed: Arc<std::sync::atomic::AtomicBool>,
    ) {
        self.inner.test_suppress_remote_acks(remote, suppressed);
    }

    /// Hold only the original Noq state for a controlled transport fixture.
    #[cfg(feature = "miocube-test-hooks")]
    #[doc(hidden)]
    pub fn test_with_state_held<T>(&self, action: impl FnOnce() -> T) -> T {
        self.inner.test_with_state_held(action)
    }
}

impl WeakConnectionHandle {
    /// Lock-free original-session liveness for transport admission callbacks.
    pub fn is_open(&self) -> bool {
        self.inner.is_open()
    }
}

/// Carries the admission guard and the original attempt budget through socket
/// registration, including cancellation before the returned future is polled.
pub(super) struct RegistrationGuard {
    pending: PendingAdmission,
    monitor: Option<noq::Connection>,
    attempt: AttemptOptions,
}

impl RegistrationGuard {
    pub(super) fn new(conn: &noq::Connection, attempt: &AttemptOptions, restricted: bool) -> Self {
        Self {
            pending: PendingAdmission(Some(conn.weak_handle())),
            monitor: restricted.then(|| conn.clone()),
            attempt: attempt.clone(),
        }
    }

    pub(super) async fn run(
        mut self,
        work: impl Future<Output = Result<RegisteredConnection, ConnectingError>> + Send,
    ) -> Result<RegisteredConnection, ConnectingError> {
        let cancellation = self.attempt.cancellation.clone();
        let result = if let Some(monitor) = self.monitor.take() {
            super::super::restricted::bounded(&self.attempt, async {
                tokio::select! { biased;
                    source = monitor.closed() => Err(e!(ConnectingError::ConnectionError { source })),
                    result = work => result,
                }
            }).await
        } else if let Some(cancellation) = cancellation {
            tokio::select! { biased;
                _ = cancellation.cancelled() => Err(e!(ConnectingError::AttemptCancelled)),
                result = work => result,
            }
        } else {
            work.await
        };
        if result.is_ok() {
            self.pending.disarm();
        }
        result
    }
}

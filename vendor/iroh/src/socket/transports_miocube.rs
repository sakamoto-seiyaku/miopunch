//! MioCube-specific socket extensions.

use super::*;

impl Transports {
    /// Current conservative send limit across the available transport types.
    pub(crate) fn max_transmit_segments(&self) -> NonZeroUsize {
        #[cfg(not(wasm_browser))]
        let ip = self.ip.create_sender().max_transmit_segments();
        #[cfg(wasm_browser)]
        let ip = None;
        ip.into_iter()
            .chain(self.custom_max_transmit_segments())
            .min()
            .unwrap_or(NonZeroUsize::MIN)
    }

    pub(crate) fn custom_shutdown_handlers(&self) -> Vec<Arc<dyn custom::CustomEndpointShutdown>> {
        self.custom
            .iter()
            .filter_map(|endpoint| endpoint.shutdown_handler())
            .collect()
    }

    /// Dynamic custom sender qualification, shared with connection maintenance.
    pub(crate) fn custom_route_senders(&self) -> Vec<Arc<dyn custom::CustomSender>> {
        self.custom
            .iter()
            .map(|transport| transport.create_sender())
            .collect()
    }
}

impl TransportsSender {
    /// A relay is unavailable only after every matching transport reports failure.
    #[cfg(not(wasm_browser))]
    pub(crate) fn wait_relay_unavailable(
        &self,
        url: RelayUrl,
        endpoint: EndpointId,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let matching: Vec<_> = self
            .relay
            .iter()
            .filter(|sender| sender.is_valid_send_addr(&url, &endpoint))
            .cloned()
            .collect();
        async move {
            if matching.is_empty() {
                std::future::pending::<()>().await;
            }
            futures_util::future::join_all(
                matching
                    .iter()
                    .map(|sender| sender.wait_unavailable(url.clone(), endpoint)),
            )
            .await;
        }
    }

    pub(crate) fn cancel_pending(&mut self, network_path: &FourTuple) {
        match network_path {
            FourTuple::Custom { remote, local } => {
                for (sender, _) in &self.custom {
                    sender.cancel_pending(remote, local.as_ref());
                }
            }
            FourTuple::Relay { url, endpoint_id } => {
                for sender in &mut self.relay {
                    sender.cancel_pending_send(url, *endpoint_id, false);
                    sender.cancel_pending_send(url, *endpoint_id, true);
                }
            }
            _ => {}
        }
    }

    pub(super) fn max_transmit_segments_for(
        &self,
        path: &FourTuple,
        local_socket: Option<noq::LocalSocketId>,
    ) -> NonZeroUsize {
        if let Some(socket) = local_socket {
            #[cfg(not(wasm_browser))]
            return self
                .ip
                .pool
                .get(LocalSocketId::from_noq(socket))
                .map_or(NonZeroUsize::MIN, |socket| socket.max_transmit_segments());
            #[cfg(wasm_browser)]
            {
                let _ = socket;
                return NonZeroUsize::MIN;
            }
        }
        match path {
            #[cfg(not(wasm_browser))]
            FourTuple::Ip { remote, local } => self.ip.max_transmit_segments_for(*local, *remote),
            FourTuple::Custom { remote, .. } => self
                .custom
                .iter()
                .filter(|(sender, _)| sender.is_valid_send_addr(remote))
                .map(|(_, limit)| *limit)
                .min()
                .unwrap_or(NonZeroUsize::MIN),
            // Relay and browser IP transmissions retain the conservative limit.
            _ => NonZeroUsize::MIN,
        }
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn ip_binding_for(
        &self,
        source: Option<IpAddr>,
        remote: SocketAddr,
    ) -> Option<SocketAddr> {
        self.ip.local_addr_for(source, remote)
    }

    pub(crate) fn poll_send_on_socket(
        self: Pin<&mut Self>,
        cx: &mut Context,
        network_path: &FourTuple,
        local_socket: Option<noq::LocalSocketId>,
        transmit: &Transmit<'_>,
        #[cfg(not(wasm_browser))] qad: Option<&QadSubmission>,
    ) -> Poll<io::Result<()>> {
        if let Some(id) = local_socket {
            #[cfg(not(wasm_browser))]
            {
                let FourTuple::Ip { remote, local } = network_path else {
                    return Poll::Ready(Err(io::Error::other(
                        "local UDP socket requires an IP path",
                    )));
                };
                return self.ip.pool.poll_send(
                    cx,
                    LocalSocketId::from_noq(id),
                    *local,
                    *remote,
                    transmit,
                );
            }
            #[cfg(wasm_browser)]
            {
                let _ = id;
                return Poll::Ready(Err(io::Error::other(
                    "local UDP sockets unsupported in browser",
                )));
            }
        }
        self.poll_send_inner(
            cx,
            network_path,
            transmit,
            #[cfg(not(wasm_browser))]
            qad,
        )
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn socket_pool(&self) -> Arc<SocketPool> {
        self.ip.pool.clone()
    }

    #[cfg(all(not(wasm_browser), feature = "miocube-test-hooks"))]
    pub(crate) fn test_force_ttl_unavailable(&mut self) {
        self.ip.pool.test_force_ttl_unavailable();
        for sender in self.ip.v4_iter_mut() {
            sender.test_force_ttl_unavailable();
        }
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn poll_send_probe_from(
        &mut self,
        cx: &mut std::task::Context<'_>,
        remote: SocketAddr,
        data: &[u8],
        ttl: u8,
        source: Option<IpAddr>,
    ) -> Poll<io::Result<bool>> {
        if remote.is_ipv6() {
            if let Some(sender) = self
                .ip
                .v6_iter_mut()
                .find(|s| s.is_valid_send_addr(source, &remote))
            {
                return sender.poll_send_probe_from(cx, remote, data, ttl, source);
            }
            if let Some(sender) = self.ip.v6_default_mut() {
                return sender.poll_send_probe_from(cx, remote, data, ttl, source);
            }
        } else {
            if let Some(sender) = self
                .ip
                .v4_iter_mut()
                .find(|s| s.is_valid_send_addr(source, &remote))
            {
                return sender.poll_send_probe_from(cx, remote, data, ttl, source);
            }
            if let Some(sender) = self.ip.v4_default_mut() {
                return sender.poll_send_probe_from(cx, remote, data, ttl, source);
            }
        }
        Poll::Ready(Err(io::Error::other(
            "no traversal transport for address family",
        )))
    }

    #[instrument(name = "poll_send", skip_all, fields(network_path = ?network_path, len = transmit.contents.len()))]
    pub(super) fn poll_send_inner(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context,
        network_path: &FourTuple,
        transmit: &Transmit<'_>,
        #[cfg(not(wasm_browser))] qad: Option<&QadSubmission>,
    ) -> Poll<io::Result<()>> {
        #[cfg(not(wasm_browser))]
        if let (Some(binding), FourTuple::Ip { remote, local }) =
            (qad.and_then(|qad| qad.binding), network_path)
        {
            if self.ip.local_addr_for(*local, *remote) != Some(binding) {
                return Poll::Ready(Err(io::Error::other("QAD observation binding changed")));
            }
        }
        match network_path {
            #[cfg(wasm_browser)]
            FourTuple::Ip { .. } => {
                return Poll::Ready(Err(io::Error::other("IP is unsupported in browser")));
            }
            #[cfg(not(wasm_browser))]
            FourTuple::Ip {
                remote: dst_addr,
                local: src,
            } => match dst_addr {
                SocketAddr::V4(_) => {
                    if let Some(sender) = self
                        .ip
                        .v4_iter_mut()
                        .find(|s| s.is_valid_send_addr(*src, dst_addr))
                    {
                        return Pin::new(sender)
                            .poll_send_observing(cx, *dst_addr, *src, transmit, qad);
                    }
                    if let Some(sender) = self.ip.v4_default_mut()
                        && sender.is_valid_default_addr(*src, dst_addr)
                    {
                        return Pin::new(sender)
                            .poll_send_observing(cx, *dst_addr, *src, transmit, qad);
                    }
                }
                SocketAddr::V6(_) => {
                    if let Some(sender) = self
                        .ip
                        .v6_iter_mut()
                        .find(|s| s.is_valid_send_addr(*src, dst_addr))
                    {
                        return Pin::new(sender)
                            .poll_send_observing(cx, *dst_addr, *src, transmit, qad);
                    }
                    if let Some(sender) = self.ip.v6_default_mut()
                        && sender.is_valid_default_addr(*src, dst_addr)
                    {
                        return Pin::new(sender)
                            .poll_send_observing(cx, *dst_addr, *src, transmit, qad);
                    }
                }
            },
            FourTuple::Relay { url, endpoint_id } => {
                return self.poll_send_relay(cx, url, *endpoint_id, transmit, None);
            }
            FourTuple::Custom { remote, local } => {
                let mut pending = false;
                for (sender, limit) in &self.custom {
                    // Carrier eligibility can change after packetization.
                    if transmit.datagram_count() <= limit.get() && sender.is_valid_send_addr(remote)
                    {
                        match sender.poll_send(cx, remote, local.as_ref(), transmit) {
                            Poll::Pending => pending = true,
                            Poll::Ready(res) => {
                                self.cancel_pending(network_path);
                                return Poll::Ready(res);
                            }
                        }
                    } else {
                        sender.cancel_pending(remote, local.as_ref());
                    }
                }
                if pending {
                    return Poll::Pending;
                }
            }
        }

        // We "blackhole" data that we have not found any usable transport for on
        // to make sure the QUIC stack picks up that currently this data does not arrive.
        trace!(%network_path, "no valid transport available");
        Poll::Ready(Ok(()))
    }

    pub(super) fn poll_send_relay(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        url: &RelayUrl,
        endpoint_id: EndpointId,
        transmit: &Transmit<'_>,
        exact: Option<Arc<RelayBootstrap>>,
    ) -> Poll<io::Result<()>> {
        let mut has_sender = false;
        for index in 0..self.relay.len() {
            let sender = &mut self.relay[index];
            if !sender.is_valid_send_addr(url, &endpoint_id) {
                continue;
            }
            has_sender = true;
            if let Poll::Ready(result) =
                sender.poll_send(cx, url.clone(), endpoint_id, transmit, exact.clone())
            {
                for (other_index, other) in self.relay.iter_mut().enumerate() {
                    if other_index != index {
                        other.cancel_pending_send(url, endpoint_id, exact.is_some());
                    }
                }
                return Poll::Ready(result);
            }
        }
        if has_sender {
            Poll::Pending
        } else {
            Poll::Ready(Ok(()))
        }
    }
}

impl Transport {
    pub(super) fn sender(&self) -> Sender {
        let bootstrap_cancel = CancellationToken::new();
        Sender {
            sock: self.sock.clone(),
            sender: self.transports.create_sender(),
            _bootstrap_owner: bootstrap_cancel.clone().drop_guard(),
            bootstrap_cancel,
            #[cfg(not(wasm_browser))]
            exact_relay: None,
            #[cfg(not(wasm_browser))]
            qad: None,
        }
    }
}

/// The addresses and native local socket of a retained protocol path.
///
/// Public transport addresses retain their original shape. Socket identity is
/// carried with the actual path, rather than encoded into a source IP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PathBinding {
    pub(crate) address: FourTuple,
    pub(crate) local_socket: Option<noq::LocalSocketId>,
}

impl PathBinding {
    pub(crate) fn from_remote(remote: Addr) -> Self {
        FourTuple::from_remote(remote).into()
    }

    pub(crate) fn new(address: FourTuple, local_socket: Option<noq::LocalSocketId>) -> Self {
        Self {
            address,
            local_socket,
        }
    }

    pub(crate) fn is_connection_bound_udp(&self) -> bool {
        self.local_socket.is_some()
    }
}

impl From<FourTuple> for PathBinding {
    fn from(address: FourTuple) -> Self {
        Self {
            address,
            local_socket: None,
        }
    }
}

impl std::ops::Deref for PathBinding {
    type Target = FourTuple;
    fn deref(&self) -> &Self::Target {
        &self.address
    }
}

impl fmt::Display for PathBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.address.fmt(f)?;
        if let Some(socket) = self.local_socket {
            write!(f, " [socket {}]", socket.get())?;
        }
        Ok(())
    }
}

#[cfg(not(wasm_browser))]
#[derive(Clone, Debug)]
pub(crate) struct ExactRelayBootstrap {
    pub(crate) address: SocketAddr,
    pub(crate) route: Arc<RelayBootstrap>,
}

/// First real datagram submission across the QAD connections in a round.
#[cfg(not(wasm_browser))]
#[derive(Clone, derive_more::Debug)]
pub(crate) struct QadSubmission {
    #[debug(skip)]
    pub(super) on_work: Arc<std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    pub(super) binding: Option<SocketAddr>,
    pub(super) source_ip: Option<IpAddr>,
}

#[cfg(not(wasm_browser))]
impl QadSubmission {
    pub(crate) fn new(on_work: impl FnOnce() + Send + 'static) -> Self {
        Self {
            on_work: Arc::new(std::sync::Mutex::new(Some(Box::new(on_work)))),
            binding: None,
            source_ip: None,
        }
    }

    // A wildcard socket and the concrete source selected on it carry distinct information.
    pub(crate) fn on_socket(mut self, binding: SocketAddr, source_ip: Option<IpAddr>) -> Self {
        self.binding = Some(binding);
        self.source_ip = source_ip;
        self
    }

    pub(super) fn submitted(&self) {
        let on_work = self.on_work.lock().expect("QAD submission").take();
        if let Some(on_work) = on_work {
            on_work();
        }
    }
}

type RelayStatusReceiver = tokio::sync::watch::Receiver<bool>;

/// Bootstrap traffic and registration failures are scoped to one physical
/// relay until the explicit QUIC candidate finishes.
#[derive(Debug)]
pub(crate) struct RelayBootstrap {
    pub(crate) released: std::sync::atomic::AtomicBool,
    pub(crate) watch_unavailable:
        std::sync::Mutex<Option<tokio::sync::oneshot::Sender<RelayStatusReceiver>>>,
}

impl Sender {
    pub(super) fn poll_send_on_socket_miocube(
        self: Pin<&mut Self>,
        noq_transmit: &noq_udp::Transmit,
        local_socket: Option<noq::LocalSocketId>,
        cx: &mut Context,
    ) -> Poll<io::Result<()>> {
        // On errors this methods prefers returning Ok(()) to Noq.  Returning an error
        // should only happen if the error is permanent and fatal and it will never be
        // possible to send anything again.  Doing so kills the Noq EndpointDriver.  Most
        // send errors are intermittent errors, returning Ok(()) in those cases will mean
        // Noq eventually considers the packets that had send errors as lost and will try
        // and re-send them.
        let mapped_addr = self.mapped_addr(noq_transmit)?;
        if local_socket.is_some() && !matches!(mapped_addr, MultipathMappedAddr::Ip(_)) {
            // A physical UDP binding never falls back to a peer-wide, relay,
            // or custom carrier while this packet is being sent.
            debug!(
                ?local_socket,
                "discarding a non-IP packet with a local UDP socket"
            );
            return Poll::Ready(Ok(()));
        }

        let network_path = match mapped_addr {
            MultipathMappedAddr::Mixed(mapped_addr) => {
                let Some(endpoint_id) = self.sock.mapped_addrs.endpoint_addrs.lookup(&mapped_addr)
                else {
                    error!(dst = ?mapped_addr, "unknown NodeIdMappedAddr, dropped transmit");
                    return Poll::Ready(Ok(()));
                };

                // Note we drop the src_ip set in the Noq Transmit.  This is only the
                // Initial packet we are sending, so we do not yet have an src address we
                // need to respond from.
                if let Some(src_ip) = noq_transmit.src_ip {
                    warn!(dst = ?mapped_addr, ?src_ip, dst_endpoint = %endpoint_id.fmt_short(),
                        "oops, flub didn't think this would happen");
                }

                match self.sock.try_send_remote_state_msg(
                    endpoint_id,
                    super::super::RemoteStateMessage::SendDatagram(
                        Box::new(self.sender.clone()),
                        OwnedTransmit::from(noq_transmit),
                        self.bootstrap_cancel.clone(),
                    ),
                ) {
                    Ok(()) => {
                        trace!(dst = ?mapped_addr, dst_endpoint = %endpoint_id.fmt_short(), "sent transmit");
                        return Poll::Ready(Ok(()));
                    }
                    Err(msg) => {
                        // We do not want to block the next send which might be on a
                        // different transport.  Instead we let Noq handle this as
                        // a lost datagram.
                        // TODO: Revisit this: we might want to do something better.
                        debug!(
                            dst = ?mapped_addr,
                            dst_endpoint = %endpoint_id.fmt_short(),
                            ?msg,
                            "RemoteStateActor inbox dropped message"
                        );
                        return Poll::Ready(Ok(()));
                    }
                };
            }
            MultipathMappedAddr::Relay(relay_mapped_addr) => {
                match self
                    .sock
                    .mapped_addrs
                    .relay_addrs
                    .lookup(&relay_mapped_addr)
                {
                    Some((url, endpoint_id)) => FourTuple::Relay { url, endpoint_id },
                    None => {
                        error!("unknown RelayMappedAddr, dropped transmit");
                        return Poll::Ready(Ok(()));
                    }
                }
            }
            MultipathMappedAddr::Custom(custom_mapped_addr) => {
                match self
                    .sock
                    .mapped_addrs
                    .custom_addrs
                    .lookup(&custom_mapped_addr)
                {
                    Some(addr) => {
                        let local = match noq_transmit
                            .src_ip
                            .and_then(|ip| CustomMappedAddr::try_from(ip).ok())
                        {
                            Some(mapped) => {
                                // A retired explicit binding must never become
                                // a source-less send through a newer link.
                                let Some(source) =
                                    self.sock.mapped_addrs.custom_addrs.lookup(&mapped)
                                else {
                                    return Poll::Ready(Ok(()));
                                };
                                Some(source)
                            }
                            None => None,
                        };
                        FourTuple::Custom {
                            remote: addr,
                            local,
                        }
                    }
                    None => {
                        error!("unknown CustomMappedAddr, dropped transmit");
                        return Poll::Ready(Ok(()));
                    }
                }
            }
            MultipathMappedAddr::Ip(socket_addr) => {
                // Ensure IPv6 mapped addresses are converted back
                let socket_addr = canonical_socket_addr(socket_addr);
                let local = noq_transmit.src_ip;
                #[cfg(not(wasm_browser))]
                let local = self
                    .qad
                    .as_ref()
                    .and_then(|qad| qad.source_ip)
                    .or(local)
                    .or_else(|| self.sock.physical_bypass_source_for_direct_udp(socket_addr));
                FourTuple::Ip {
                    remote: socket_addr,
                    local,
                }
            }
        };

        let transmit = Transmit {
            ecn: noq_transmit.ecn,
            contents: noq_transmit.contents,
            segment_size: noq_transmit.segment_size,
        };
        #[cfg(not(wasm_browser))]
        let exact = self
            .exact_relay
            .as_ref()
            .filter(|route| {
                route.address == noq_transmit.destination
                    && !route
                        .route
                        .released
                        .load(std::sync::atomic::Ordering::Acquire)
            })
            .map(|route| route.route.clone());
        #[cfg(wasm_browser)]
        let exact = None;
        let mut this = self.project();

        let sent = if exact.is_some()
            && let FourTuple::Relay { url, endpoint_id } = &network_path
        {
            this.sender
                .as_mut()
                .poll_send_relay(cx, url, *endpoint_id, &transmit, exact)
        } else {
            this.sender.as_mut().poll_send_on_socket(
                cx,
                &network_path,
                local_socket,
                &transmit,
                #[cfg(not(wasm_browser))]
                this.qad.as_ref(),
            )
        };
        if let FourTuple::Ip { remote, local } = &network_path
            && let Poll::Ready(result) = &sent
        {
            static TRACE_PEER_IPV6: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            static TRACE_PEER_UDP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let trace_v6 = *TRACE_PEER_IPV6
                .get_or_init(|| std::env::var_os("MIOCUBE_TRACE_PEER_IPV6").is_some());
            let trace_udp = trace_v6
                || *TRACE_PEER_UDP
                    .get_or_init(|| std::env::var_os("MIOCUBE_TRACE_PEER_UDP").is_some());
            if remote.is_ipv6() && trace_v6 {
                eprintln!(
                    "PEER_IPV6 transport-submit target={remote} source={local:?} socket={local_socket:?} bytes={} result={result:?}",
                    transmit.contents.len(),
                );
            } else if result.is_err() && trace_udp {
                eprintln!(
                    "PEER_UDP transport-submit target={remote} source={local:?} socket={local_socket:?} bytes={} segment={:?} result={result:?}",
                    transmit.contents.len(),
                    transmit.segment_size,
                );
            }
        }
        match sent {
            Poll::Ready(Ok(())) => {
                trace!(
                    dst = %network_path,
                    len = transmit.contents.len(),
                    datagram_count = transmit.datagram_count(),
                    "sent transmit"
                );
                Poll::Ready(Ok(()))
            }
            #[cfg(not(wasm_browser))]
            Poll::Ready(Err(err)) if noq_udp::is_msg_size_err(&err) => {
                static LAST_MSG_SIZE_WARN_MS: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as u64);
                let prev = LAST_MSG_SIZE_WARN_MS.load(std::sync::atomic::Ordering::Relaxed);
                if now_ms.saturating_sub(prev) >= 5_000
                    && LAST_MSG_SIZE_WARN_MS
                        .compare_exchange(
                            prev,
                            now_ms,
                            std::sync::atomic::Ordering::Relaxed,
                            std::sync::atomic::Ordering::Relaxed,
                        )
                        .is_ok()
                {
                    warn!(
                        dst = %network_path,
                        bytes = transmit.contents.len(),
                        segment_size = ?transmit.segment_size,
                        error = %err,
                        "UDP transmit exceeded local egress MTU (EMSGSIZE); feeding back to QUIC",
                    );
                }
                Poll::Ready(Err(err))
            }
            Poll::Ready(Err(ref err)) => {
                debug!(dst=%network_path, "dropped transmit: {err:#}");
                Poll::Ready(Ok(()))
            }
            // Noq keeps the original packet per blocked path and can still
            // drive unrelated paths while this relay becomes writable.
            Poll::Pending => Poll::Pending,
        }
    }
}

impl NetworkChangeSender {
    pub(crate) fn refresh_custom_addresses(&self) {
        for sender in &self.custom {
            sender.network_changed();
        }
    }

    /// Rebinds underlying connections, if necessary.
    pub(crate) fn rebind_families(&self, changed: [bool; 2]) -> std::io::Result<()> {
        let mut res = Ok(());

        #[cfg(not(wasm_browser))]
        for transport in &self.ip {
            if !changed[usize::from(transport.is_ipv6())] {
                continue;
            }
            if let Err(err) = transport.rebind() {
                warn!("failed to rebind {:?}", err);
                res = Err(err);
            }
        }

        for transport in &self.relay {
            if let Err(err) = transport.rebind() {
                warn!("failed to rebind {:?}", err);
                res = Err(err);
            }
        }
        res
    }
}

impl<'a> Transmit<'a> {
    /// Creates a transmit payload for a custom transport.
    pub fn new(contents: &'a [u8], segment_size: Option<usize>) -> Self {
        Self {
            ecn: None,
            contents,
            segment_size,
        }
    }
}

#[cfg_attr(not(feature = "unstable-custom-transports"), allow(unreachable_pub))]
impl FourTuple {
    /// Returns `true` if this is a custom transport path.
    pub fn is_custom(&self) -> bool {
        matches!(self, Self::Custom { .. })
    }
}

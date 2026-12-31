//! The relay actor.
//!
//! The [`RelayActor`] handles all the relay connections.  It is helped by the
//! [`ActiveRelayActor`] which handles a single relay connection.
//!
//! - The [`RelayActor`] manages all connections to relay servers.
//!   - It starts a new [`ActiveRelayActor`] for each relay server needed.
//!   - The [`ActiveRelayActor`] will exit when unused.
//!     - Unless it is for the home relay, this one never exits.
//!   - Each [`ActiveRelayActor`] uses a relay [`Client`].
//!     - The relay [`Client`] is a `Stream` and `Sink` directly connected to the
//!       `TcpStream` connected to the relay server.
//!   - Each [`ActiveRelayActor`] will try and maintain a connection with the relay server.
//!     - If connections fail, exponential backoff is used for reconnections.
//! - When `AsyncUdpSocket` needs to send datagrams:
//!   - The [`RelayActor`] resolves the exact relay's bounded queue.
//!   - The sender waits for that queue's capacity without blocking other relays.
//!   - The ActiveRelayActor sends datagrams directly to the relay server.
//! - The relay receive path is:
//!   - Whenever [`ActiveRelayActor`] is connected it reads from the underlying `TcpStream`.
//!   - Received datagrams are placed on an mpsc channel that now bypasses the
//!     [`RelayActor`] and goes straight to the `AsyncUpdSocket` interface.
//!
//! [`Client`]: iroh_relay::client::Client

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    net::{IpAddr, SocketAddr},
    pin::{Pin, pin},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use backon::{Backoff, BackoffBuilder, ExponentialBuilder};
use iroh_base::{EndpointId, RelayUrl, SecretKey};
use iroh_relay::{
    self as relay, PingTracker, RelayMap,
    client::{
        Client, ConnectError, RecvError, SendError, relay_diagnostic, relay_diagnostics_enabled,
    },
    protos::{
        handshake,
        relay::{ClientToRelayMsg, Datagrams, RelayToClientMsg, Status},
    },
};
use n0_error::{AnyError, e, stack_error};
use n0_future::{
    MaybeFuture, SinkExt, StreamExt,
    task::{JoinError, JoinSet},
    time::{self, Duration, Instant, MissedTickBehavior},
};
use n0_watcher::{Watchable, Watcher};
use netwatch::interfaces;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, Level, debug, error, event, info, info_span, instrument, trace, warn};
use url::Url;

#[cfg(not(wasm_browser))]
use crate::dns::DnsResolver;
use crate::{endpoint::RelayStatus, net_report::Report, socket::Metrics as SocketMetrics};

/// How long a non-home relay connection needs to be idle (last written to) before we close it.
const RELAY_INACTIVE_CLEANUP_TIME: Duration = Duration::from_secs(60);

/// Interval in which we ping the relay server to ensure the connection is alive.
///
/// The default QUIC max_idle_timeout is 30s, so setting that to half this time gives some
/// chance of recovering.
const PING_INTERVAL: Duration = Duration::from_secs(15);

/// Number of datagrams which can be sent to the relay server in one batch.
///
/// This means while this batch is sending to the server no other relay protocol frames can
/// be sent to the server, e.g. no Ping frames or so.  While the maximum packet size is
/// rather large, each item can typically be expected to up to 1500 or the max GSO size.
const SEND_DATAGRAM_BATCH_SIZE: usize = 8;

enum Direction<R, W> {
    Read(R),
    Write(W),
}

async fn next_io<R, W>(
    read_first: bool,
    read: impl Future<Output = R>,
    write: impl Future<Output = W>,
) -> Direction<R, W> {
    use std::task::Poll;
    let mut read = pin!(read);
    let mut write = pin!(write);
    std::future::poll_fn(|cx| {
        if read_first {
            if let Poll::Ready(value) = read.as_mut().poll(cx) {
                return Poll::Ready(Direction::Read(value));
            }
            write.as_mut().poll(cx).map(Direction::Write)
        } else {
            if let Poll::Ready(value) = write.as_mut().poll(cx) {
                return Poll::Ready(Direction::Write(value));
            }
            read.as_mut().poll(cx).map(Direction::Read)
        }
    })
    .await
}

fn stable_session(established: bool, uptime: Duration) -> bool {
    established && uptime >= PING_INTERVAL
}

/// Timeout for establishing the relay connection.
///
/// This includes DNS, dialing the server, upgrading the connection, and completing the
/// handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Time after which the [`ActiveRelayActor`] will drop undeliverable datagrams.
///
/// When the [`ActiveRelayActor`] is not connected it can not deliver datagrams.  However it
/// will still receive datagrams to send from the [`RelayActor`].  If connecting takes
/// longer than this timeout datagrams will be dropped.
///
/// This value is set to 3 times the QUIC initial Probe Timeout (PTO).
const UNDELIVERABLE_DATAGRAM_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) fn trace_datagrams(
    stage: &str,
    relay: &RelayUrl,
    peer: EndpointId,
    datagrams: &Datagrams,
) {
    if relay_diagnostics_enabled() {
        let size = datagrams
            .segment_size
            .map(|size| usize::from(size.get()))
            .unwrap_or(datagrams.contents.len().max(1));
        for packet in datagrams.contents.chunks(size) {
            let mut tag = [0; 8];
            tag.copy_from_slice(&blake3::hash(packet).as_bytes()[..8]);
            relay_diagnostic(format_args!(
                "{stage} relay={} peer={} bytes={} packet={:016x}",
                relay.host_str().unwrap_or_default(),
                peer.fmt_short(),
                packet.len(),
                u64::from_be_bytes(tag),
            ));
        }
    }
}

/// Timeout for closing the relay connection gracefully.
///
/// Must stay below the time the [`RelayActor`] waits for its [`ActiveRelayActor`]s to shut down.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// An actor which handles the connection to a single relay server.
///
/// It is responsible for maintaining the connection to the relay server and handling all
/// communication with it.
///
/// The actor shuts down itself on inactivity: inactivity is determined when no more
/// datagrams are being queued to send.
///
/// This actor has 3 main states it can be in, each has it's dedicated run loop:
///
/// - Dialing the relay server.
///
///   This will continuously dial the server until connected, using exponential backoff if
///   it can not connect.  See [`ActiveRelayActor::run_dialing`].
///
/// - Connected to the relay server.
///
///   This state allows receiving from the relay server, though sending is idle in this
///   state.  See [`ActiveRelayActor::run_connected`].
///
/// - Sending to the relay server.
///
///   This is a sub-state of `connected` so the actor can still be receiving from the relay
///   server at this time.  However it is actively sending data to the server so can not
///   consume any further items from inboxes which will result in sending more data to the
///   server until the actor goes back to the `connected` state.
///
/// All these are driven from the top-level [`ActiveRelayActor::run`] loop.
#[derive(Debug)]
struct ActiveRelayActor {
    // The inboxes and channels this actor communicates over.
    /// Inbox for messages which should be handled without any blocking.
    prio_inbox: mpsc::Receiver<ActiveRelayPrioMessage>,
    /// Inbox for messages which involve sending to the relay server.
    inbox: mpsc::Receiver<ActiveRelayMessage>,
    /// Queue for received relay datagrams.
    relay_datagrams_recv: mpsc::Sender<RelayRecvDatagram>,
    /// Channel on which we queue packets to send to the relay.
    relay_datagrams_send: mpsc::Receiver<RelaySendItem>,
    pending_send: Option<RelaySendItem>,
    connected_at: Option<Instant>,

    // Other actor state.
    /// The relay server for this actor.
    url: RelayUrl,
    /// Connection options retained so credentials can be hot-reloaded without
    /// recreating the endpoint.
    connection_opts: RelayConnectionOptions,
    /// Builder which can repeatedly build a relay client.
    relay_client_builder: relay::client::ClientBuilder,
    /// Whether or not this is the home relay server.
    ///
    /// The home relay server needs to maintain it's connection to the relay server, even if
    /// the relay actor is otherwise idle.
    is_home_relay: bool,
    /// When this expires the actor has been idle and should shut down.
    ///
    /// Unless it is managing the home relay connection.  Inactivity is only tracked on the
    /// last datagram sent to the relay, received datagrams will trigger QUIC ACKs which is
    /// sufficient to keep active connections open.
    inactive_timeout: Pin<Box<time::Sleep>>,
    /// Token indicating the [`ActiveRelayActor`] should stop.
    stop_token: CancellationToken,
    metrics: Arc<SocketMetrics>,
    my_relay: HomeRelayWatch,
    unavailable: watch::Sender<bool>,
}

/// Redacted, zeroize-on-drop wrapper around a relay bearer token so actor
/// options and handles never print secret tokens in `Debug` logs or leave
/// cleartext copies on the heap after rotation.
#[derive(Clone, PartialEq, Eq)]
struct RelayAuthToken(String);

impl RelayAuthToken {
    fn from_opt(token: Option<String>) -> Option<Self> {
        token.map(Self)
    }

    fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for RelayAuthToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("\"[REDACTED]\"")
    }
}

impl Drop for RelayAuthToken {
    fn drop(&mut self) {
        // SAFETY: zeroing UTF-8 bytes produces valid all-NUL UTF-8 before clearing.
        unsafe {
            for byte in self.0.as_bytes_mut() {
                std::ptr::write_volatile(byte, 0);
            }
        }
        self.0.clear();
    }
}

#[derive(Debug)]
enum ActiveRelayMessage {
    /// Triggers a connection check to the relay server.
    ///
    /// Sometimes it is known the local network interfaces have changed in which case it
    /// might be prudent to check if the relay connection is still working.  `Vec<IpAddr>`
    /// should contain the current local IP addresses.  If the connection uses a local
    /// socket with an IP address in this list the relay server will be pinged.  If the
    /// connection uses a local socket with an IP address not in this list the server will
    /// always re-connect.
    CheckConnection { local_ips: Vec<IpAddr> },
    /// Sets this relay as the home relay, or not.
    SetHomeRelay(bool),
    /// Updates the relay's auth token and forces an immediate reconnect.
    UpdateAuthToken(Option<RelayAuthToken>),
    #[cfg(test)]
    GetLocalAddr(oneshot::Sender<Option<SocketAddr>>),
    #[cfg(test)]
    PingServer(oneshot::Sender<()>),
}

/// Messages for the [`ActiveRelayActor`] which should never block.
///
/// Most messages in the [`ActiveRelayMessage`] enum trigger sending to the relay server,
/// which can be blocking.  So the actor may not always be processing that inbox.  Messages
/// here are processed immediately.
#[derive(Debug)]
enum ActiveRelayPrioMessage {
    /// Returns whether or not this relay can reach the EndpointId.
    HasEndpointRoute(EndpointId, oneshot::Sender<bool>),
}

/// Configuration needed to start an [`ActiveRelayActor`].
#[derive(Debug)]
struct ActiveRelayActorOptions {
    url: RelayUrl,
    prio_inbox_: mpsc::Receiver<ActiveRelayPrioMessage>,
    inbox: mpsc::Receiver<ActiveRelayMessage>,
    relay_datagrams_send: mpsc::Receiver<RelaySendItem>,
    relay_datagrams_recv: mpsc::Sender<RelayRecvDatagram>,
    connection_opts: RelayConnectionOptions,
    stop_token: CancellationToken,
    metrics: Arc<SocketMetrics>,
    my_relay: HomeRelayWatch,
    unavailable: watch::Sender<bool>,
}

/// Configuration needed to create a connection to a relay server.
#[derive(Debug, Clone)]
struct RelayConnectionOptions {
    secret_key: SecretKey,
    #[cfg(not(wasm_browser))]
    dns_resolver: DnsResolver,
    proxy_url: Option<Url>,
    min_protocol_version: crate::RelayProtocolVersion,
    prefer_ipv6: Arc<AtomicBool>,
    tls_config: rustls::ClientConfig,
    auth_token: Option<RelayAuthToken>,
}

/// Possible reasons for a failed relay connection.
#[allow(missing_docs)]
#[stack_error(derive, add_meta)]
enum RelayConnectionError {
    #[error("Failed to connect to relay server")]
    Dial { source: DialError },
    #[error("Failed to handshake with relay server")]
    Handshake { source: RunError },
    #[error("Lost connection to relay server")]
    Established { source: RunError },
}

#[allow(missing_docs)]
#[stack_error(derive, add_meta)]
enum RunError {
    #[error("Send timeout")]
    SendTimeout,
    #[error("Ping timeout")]
    PingTimeout,
    #[error("Local IP no longer valid")]
    LocalIpInvalid,
    #[error("No local address")]
    LocalAddrMissing,
    #[error("Stream closed by server.")]
    StreamClosedServer,
    #[error("Client stream read failed")]
    ClientStreamRead {
        #[error(std_err)]
        source: RecvError,
    },
    #[error("Client stream write failed")]
    ClientStreamWrite {
        #[error(std_err)]
        source: SendError,
    },
}

fn check_relay_local_addr(
    local_ips: &[IpAddr],
    local_addr: Option<SocketAddr>,
) -> Result<(), RunError> {
    // A browser has no local interface list or WebSocket socket address.
    // In that case the ping below is the available connection check.
    if local_ips.is_empty() && local_addr.is_none() {
        return Ok(());
    }
    match local_addr {
        Some(addr) if local_ips.contains(&addr.ip()) => Ok(()),
        Some(_) => Err(e!(RunError::LocalIpInvalid)),
        None => Err(e!(RunError::LocalAddrMissing)),
    }
}

#[allow(missing_docs)]
#[stack_error(derive, add_meta)]
enum DialError {
    #[error("timeout (>{timeout:?}) trying to establish a connection")]
    Timeout { timeout: Duration },
    #[error("unable to connect")]
    Connect { source: ConnectError },
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum BackoffWake {
    Shutdown,
    Retry,
    ReconnectNow,
}

impl ActiveRelayActor {
    fn new(opts: ActiveRelayActorOptions) -> Self {
        let ActiveRelayActorOptions {
            url,
            prio_inbox_: prio_inbox,
            inbox,
            relay_datagrams_send,
            relay_datagrams_recv,
            connection_opts,
            stop_token,
            metrics,
            my_relay,
            unavailable,
        } = opts;
        let relay_client_builder = Self::create_relay_builder(url.clone(), connection_opts.clone());
        ActiveRelayActor {
            prio_inbox,
            inbox,
            relay_datagrams_recv,
            relay_datagrams_send,
            url,
            connection_opts,
            relay_client_builder,
            pending_send: None,
            connected_at: None,
            is_home_relay: false,
            inactive_timeout: Box::pin(time::sleep(RELAY_INACTIVE_CLEANUP_TIME)),
            stop_token,
            metrics,
            my_relay,
            unavailable,
        }
    }

    fn update_auth_token(&mut self, auth_token: Option<RelayAuthToken>) {
        self.connection_opts.auth_token = auth_token;
        self.relay_client_builder =
            Self::create_relay_builder(self.url.clone(), self.connection_opts.clone());
    }

    fn create_relay_builder(
        url: RelayUrl,
        opts: RelayConnectionOptions,
    ) -> relay::client::ClientBuilder {
        let RelayConnectionOptions {
            secret_key,
            #[cfg(not(wasm_browser))]
            dns_resolver,
            proxy_url,
            min_protocol_version,
            prefer_ipv6,
            tls_config,
            auth_token,
        } = opts;

        let mut builder = relay::client::ClientBuilder::new(
            url,
            secret_key,
            #[cfg(not(wasm_browser))]
            dns_resolver,
        )
        .tls_client_config(tls_config)
        .min_protocol_version(min_protocol_version)
        .address_family_selector(move || prefer_ipv6.load(Ordering::Relaxed));
        if let Some(proxy_url) = proxy_url {
            builder = builder.proxy_url(proxy_url);
        }

        if let Some(token) = auth_token {
            builder = builder.auth_token(token.expose().to_owned());
        }
        builder
    }

    /// The main actor run loop.
    ///
    /// Primarily switches between the dialing and connected states.
    async fn run(mut self) {
        let mut backoff = Self::build_backoff();

        loop {
            match self.run_once().await {
                Ok(false) => break,
                Ok(true) => {
                    backoff = Self::build_backoff();
                    self.connected_at = None;
                    continue;
                }
                Err(err) => {
                    debug!("{err:#}");
                    if matches!(
                        err,
                        RelayConnectionError::Dial {
                            source: DialError::Connect { .. },
                            ..
                        }
                    ) {
                        self.unavailable.send_replace(true);
                    }
                    let was_established = matches!(err, RelayConnectionError::Established { .. });
                    let last_failure = Some(Arc::new(RelayConnectionFailure::new(err)));
                    self.my_relay.set_status(
                        &self.url,
                        RelayConnectionState::Disconnected { last_failure },
                    );
                    let uptime = self
                        .connected_at
                        .take()
                        .map_or(Duration::ZERO, |at| at.elapsed());
                    if !self.is_home_relay && self.pending_send.is_none() {
                        debug!("non-home relay idle after failure; parking until demand");
                        match self.sleep_backoff(None).await {
                            BackoffWake::Shutdown => break,
                            BackoffWake::Retry => {}
                            BackoffWake::ReconnectNow => {
                                backoff = Self::build_backoff();
                            }
                        }
                    } else if !stable_session(was_established, uptime) {
                        // An immediate Pong followed by EOF still counts as a failure.
                        let Some(delay) = backoff.next() else {
                            debug!("retries exceeded");
                            break;
                        };
                        debug!("retry in {delay:?}");
                        match self.sleep_backoff(Some(delay)).await {
                            BackoffWake::Shutdown => break,
                            BackoffWake::Retry => {}
                            BackoffWake::ReconnectNow => {
                                backoff = Self::build_backoff();
                            }
                        }
                    } else {
                        // Allow a fast first reconnect after sustained service.
                        backoff = Self::build_backoff();
                    }
                }
            }
        }
        debug!("exiting");
    }

    /// Waits out a reconnect backoff delay while still answering priority messages.
    ///
    /// Other active relays may query [`ActiveRelayPrioMessage::HasEndpointRoute`] on this
    /// relay while it is backing off, e.g. when [`RelayActor`] is looking for an existing
    /// relay connection to an endpoint. Answering immediately (with `false`, since a
    /// disconnected relay cannot have an endpoint route) keeps that lookup from stalling
    /// for however long is left of this relay's own unrelated backoff.
    ///
    /// The inbox and the inactivity timeout are served as in [`Self::run_dialing`], whose
    /// dial can fail before it gets to them.
    ///
    /// Returns [`BackoffWake::Shutdown`] if the actor should shut down instead of retrying.
    async fn sleep_backoff(&mut self, delay: Option<Duration>) -> BackoffWake {
        let parked_idle = delay.is_none();
        let sleep = time::sleep(delay.unwrap_or(Duration::from_secs(3600)));
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                biased;
                _ = self.stop_token.cancelled() => {
                    debug!("Shutdown.");
                    return BackoffWake::Shutdown;
                }
                msg = self.prio_inbox.recv() => {
                    let Some(msg) = msg else {
                        warn!("Priority inbox closed, shutdown.");
                        return BackoffWake::Shutdown;
                    };
                    match msg {
                        ActiveRelayPrioMessage::HasEndpointRoute(_peer, sender) => {
                            sender.send(false).ok();
                        }
                    }
                }
                msg = self.inbox.recv() => {
                    let Some(msg) = msg else {
                        debug!("Inbox closed, shutdown.");
                        return BackoffWake::Shutdown;
                    };
                    match msg {
                        ActiveRelayMessage::CheckConnection { .. } => {
                            // A changed attachment merits an immediate attempt,
                            // but does not prove the server has stabilized.
                            return BackoffWake::Retry;
                        }
                        ActiveRelayMessage::UpdateAuthToken(token) => {
                            self.update_auth_token(token);
                            return BackoffWake::ReconnectNow;
                        }
                        ActiveRelayMessage::SetHomeRelay(is_home) => {
                            self.set_home_relay(is_home);
                            if is_home && parked_idle {
                                return BackoffWake::Retry;
                            }
                        }
                        other => self.handle_msg_while_disconnected(other),
                    }
                }
                pending = Self::next_pending(&mut self.relay_datagrams_send, &mut self.pending_send) => {
                    let Some(at) = pending else { return BackoffWake::Shutdown; };
                    self.note_demand(at);
                    if parked_idle {
                        self.unavailable.send_replace(false);
                        return BackoffWake::Retry;
                    }
                }
                _ = &mut self.inactive_timeout, if !self.is_home_relay => {
                    debug!(?RELAY_INACTIVE_CLEANUP_TIME, "Inactive, exiting.");
                    return BackoffWake::Shutdown;
                }
                _ = &mut sleep, if !parked_idle => return BackoffWake::Retry,
            }
        }
    }

    /// Handles an inbox message while not connected to the relay server.
    fn handle_msg_while_disconnected(&mut self, msg: ActiveRelayMessage) {
        match msg {
            ActiveRelayMessage::SetHomeRelay(is_home) => {
                self.set_home_relay(is_home);
            }
            ActiveRelayMessage::CheckConnection { .. } => {}
            ActiveRelayMessage::UpdateAuthToken(token) => {
                self.update_auth_token(token);
            }
            #[cfg(test)]
            ActiveRelayMessage::GetLocalAddr(sender) => {
                sender.send(None).ok();
            }
            #[cfg(test)]
            ActiveRelayMessage::PingServer(sender) => {
                drop(sender);
            }
        }
    }

    fn build_backoff() -> impl Backoff {
        ExponentialBuilder::new()
            .with_min_delay(Duration::from_millis(10))
            // backon adds up to another base delay *after* applying this
            // cap. Keep the jittered sleep within one heartbeat so even a
            // quiet home relay retries before QUIC's idle window runs out.
            .with_max_delay(PING_INTERVAL / 2)
            .with_jitter()
            .without_max_times()
            .build()
    }

    /// Attempt to connect to the relay, and run the connected actor loop.
    ///
    /// Returns `Ok(false)` if the actor loop should shut down, `Ok(true)` if credentials were
    /// hot-reloaded and the actor should reconnect immediately, or `Err` if dialing failed
    /// or the connection was lost.
    #[allow(clippy::result_large_err)]
    async fn run_once(&mut self) -> Result<bool, RelayConnectionError> {
        let dial_start = Instant::now();
        relay_diagnostic(format_args!(
            "dial-start relay={} home={}",
            self.url.host_str().unwrap_or_default(),
            self.is_home_relay
        ));
        self.my_relay
            .set_status(&self.url, RelayConnectionState::Connecting);
        self.unavailable.send_replace(false);
        let client = match self.run_dialing().instrument(info_span!("dialing")).await {
            Some(Ok(client)) => client,
            Some(Err(err)) => {
                relay_diagnostic(format_args!(
                    "dial-failed relay={} elapsed_ms={}",
                    self.url.host_str().unwrap_or_default(),
                    dial_start.elapsed().as_millis()
                ));
                self.metrics.relay_conns_failed.inc();
                return Err(e!(RelayConnectionError::Dial, err));
            }
            None => return Ok(false),
        };
        relay_diagnostic(format_args!(
            "dial-ready relay={} elapsed_ms={} home={}",
            self.url.host_str().unwrap_or_default(),
            dial_start.elapsed().as_millis(),
            self.is_home_relay
        ));
        self.my_relay
            .set_status(&self.url, RelayConnectionState::Connected);
        self.unavailable.send_replace(false);
        self.metrics.relay_conns_success.inc();
        self.connected_at = Some(Instant::now());
        let res = self
            .run_connected(client)
            .instrument(info_span!("connected"))
            .await;
        relay_diagnostic(format_args!(
            "disconnected relay={} clean={}",
            self.url.host_str().unwrap_or_default(),
            res.is_ok()
        ));
        self.metrics.relay_conns_closed.inc();
        res
    }

    fn note_demand(&mut self, queued_at: Instant) {
        self.inactive_timeout
            .as_mut()
            .reset(queued_at + RELAY_INACTIVE_CLEANUP_TIME);
    }

    // One staged FIFO head spans dial attempts and backoff. Waiting on an
    // empty queue has no timer, and expiring the head is not new demand.
    async fn next_pending(
        queue: &mut mpsc::Receiver<RelaySendItem>,
        head: &mut Option<RelaySendItem>,
    ) -> Option<Instant> {
        loop {
            if let Some(item) = head.as_ref() {
                time::sleep_until(item.queued_at + UNDELIVERABLE_DATAGRAM_TIMEOUT).await;
                *head = None;
            }
            let item = queue.recv().await?;
            if item.live() {
                let queued_at = item.queued_at;
                *head = Some(item);
                return Some(queued_at);
            }
        }
    }

    async fn receive_batch(
        queue: &mut mpsc::Receiver<RelaySendItem>,
        head: &mut Option<RelaySendItem>,
        batch: &mut Vec<RelaySendItem>,
    ) -> usize {
        if let Some(item) = head.take() {
            batch.push(item);
            return 1;
        }
        queue.recv_many(batch, SEND_DATAGRAM_BATCH_SIZE).await
    }

    fn set_home_relay(&mut self, is_home: bool) {
        let prev = std::mem::replace(&mut self.is_home_relay, is_home);
        if self.is_home_relay != prev {
            event!(
                target: "iroh::_events::relay::home_changed",
                Level::DEBUG,
                url = %self.url,
                home_relay = self.is_home_relay,
            );
        }
    }

    /// Actor loop when connecting to the relay server.
    ///
    /// Returns `None` if the actor needs to shut down.  Returns `Some(Ok(client))` when the
    /// connection is established, and `Some(Err(err))` if dialing the relay failed.
    async fn run_dialing(&mut self) -> Option<Result<iroh_relay::client::Client, DialError>> {
        trace!("Actor loop: connecting to relay.");

        loop {
            let dialing_fut = self.dial_relay();
            tokio::pin!(dialing_fut);
            let restart = loop {
                tokio::select! {
                    biased;
                    _ = self.stop_token.cancelled() => {
                        debug!("Shutdown.");
                        return None;
                    }
                    msg = self.prio_inbox.recv() => {
                        let Some(msg) = msg else {
                            warn!("Priority inbox closed, shutdown.");
                            return None;
                        };
                        match msg {
                            ActiveRelayPrioMessage::HasEndpointRoute(_peer, sender) => {
                                sender.send(false).ok();
                            }
                        }
                    }
                    res = &mut dialing_fut => {
                        return Some(res);
                    }
                    msg = self.inbox.recv() => {
                        let Some(msg) = msg else {
                            debug!("Inbox closed, shutdown.");
                            return None;
                        };
                        if let ActiveRelayMessage::UpdateAuthToken(token) = msg {
                            self.update_auth_token(token);
                            break true;
                        }
                        self.handle_msg_while_disconnected(msg);
                    }
                    pending = Self::next_pending(&mut self.relay_datagrams_send, &mut self.pending_send) => {
                        let Some(at) = pending else { return None; };
                        self.note_demand(at);
                    }
                    _ = &mut self.inactive_timeout, if !self.is_home_relay => {
                        debug!(?RELAY_INACTIVE_CLEANUP_TIME, "Inactive, exiting.");
                        return None;
                    }
                }
            };
            if !restart {
                return None;
            }
            debug!(url = %self.url, "Relay auth token updated while dialing; restarting dial");
        }
    }

    /// Returns a future which will complete once connected to the relay server.
    ///
    /// The future only completes once the connection is established and retries
    /// connections.  It currently does not ever return `Err` as the retries continue
    /// forever.
    // This is using `impl Future` to return a future without a reference to self.
    fn dial_relay(&self) -> impl Future<Output = Result<Client, DialError>> + use<> {
        let client_builder = self.relay_client_builder.clone();
        async move {
            match time::timeout(CONNECT_TIMEOUT, client_builder.connect()).await {
                Ok(Ok(client)) => Ok(client),
                Ok(Err(err)) => Err(e!(DialError::Connect, err)),
                Err(_) => Err(e!(DialError::Timeout {
                    timeout: CONNECT_TIMEOUT
                })),
            }
        }
    }

    /// Runs the actor loop when connected to a relay server.
    ///
    /// Returns `Ok(false)` if the actor needs to shut down, `Ok(true)` if credentials changed
    /// and it should immediately reconnect, or `Err` if the connection was lost.
    #[allow(clippy::result_large_err)]
    async fn run_connected(
        &mut self,
        client: iroh_relay::client::Client,
    ) -> Result<bool, RelayConnectionError> {
        trace!("Actor loop: connected to relay");
        event!(
            target: "iroh::_events::relay::connected",
            Level::DEBUG,
            url = %self.url,
            home_relay = self.is_home_relay,
        );

        let (mut client_stream, client_sink) = client.split();
        let mut client_sink = client_sink.sink_map_err(|e| e!(RunError::ClientStreamWrite, e));

        let mut state = ConnectedRelayState {
            ping_tracker: PingTracker::default(),
            endpoints_present: BTreeSet::new(),
            last_packet_src: None,
            pong_pending: None,
            established: false,
            rate_limited: false,
            #[cfg(test)]
            test_pong: None,
        };

        // A buffer to pass through multiple datagrams at once as an optimisation.
        let mut send_datagrams_buf = Vec::with_capacity(SEND_DATAGRAM_BATCH_SIZE);
        let mut read_first = true;

        // Regularly send pings so we know the connection is healthy.
        // The first ping will be sent immediately.
        let mut ping_interval = time::interval(PING_INTERVAL);
        ping_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

        let res = loop {
            if let Some(data) = state.pong_pending.take() {
                let fut = client_sink.send(ClientToRelayMsg::Pong(data));
                self.run_sending(fut, &mut state, &mut client_stream)
                    .await?;
            }
            tokio::select! {
                biased;
                _ = self.stop_token.cancelled() => {
                    debug!("Shutdown.");
                    break Ok(false);
                }
                msg = self.prio_inbox.recv() => {
                    let Some(msg) = msg else {
                        warn!("Priority inbox closed, shutdown.");
                        break Ok(false);
                    };
                    match msg {
                        ActiveRelayPrioMessage::HasEndpointRoute(peer, sender) => {
                            let has_peer = state.endpoints_present.contains(&peer);
                            sender.send(has_peer).ok();
                        }
                    }
                }
                _ = state.ping_tracker.timeout() => {
                    break Err(e!(RunError::PingTimeout));
                }
                _ = ping_interval.tick() => {
                    let data = state.ping_tracker.new_ping();
                    let fut = client_sink.send(ClientToRelayMsg::Ping(data));
                    self.run_sending(fut, &mut state, &mut client_stream).await?;
                }
                msg = self.inbox.recv() => {
                    let Some(msg) = msg else {
                        warn!("Inbox closed, shutdown.");
                        break Ok(false);
                    };
                    match msg {
                        ActiveRelayMessage::SetHomeRelay(is_home) => {
                            self.set_home_relay(is_home);
                            // We are in `run_connected`, so if we just became the home
                            // relay, publish `Connected` (the `RelayActor` only sets
                            // `Connecting` on the URL change since it cannot know our
                            // actual state).
                            if is_home {
                                self.my_relay
                                    .set_status(&self.url, RelayConnectionState::Connected);
                            }
                        }
                        ActiveRelayMessage::CheckConnection { local_ips } => {
                            if let Err(error) =
                                check_relay_local_addr(&local_ips, client_stream.local_addr())
                            {
                                break Err(error);
                            }
                            let data = state.ping_tracker.new_ping();
                            let fut = client_sink.send(ClientToRelayMsg::Ping(data));
                            self.run_sending(fut, &mut state, &mut client_stream).await?;
                        }
                        ActiveRelayMessage::UpdateAuthToken(token) => {
                            self.update_auth_token(token);
                            debug!(url = %self.url, "Relay auth token updated while connected; reconnecting");
                            break Ok(true);
                        }
                        #[cfg(test)]
                        ActiveRelayMessage::GetLocalAddr(sender) => {
                            let addr = client_stream.local_addr();
                            sender.send(addr).ok();
                        }
                        #[cfg(test)]
                        ActiveRelayMessage::PingServer(sender) => {
                            let data = rand::random();
                            state.test_pong = Some((data, sender));
                            let fut = client_sink.send(ClientToRelayMsg::Ping(data));
                            self.run_sending(fut, &mut state, &mut client_stream).await?;
                        }
                    }
                }
                _ = &mut self.inactive_timeout, if !self.is_home_relay => {
                    break Ok(false);
                }
                io = next_io(
                    read_first,
                    client_stream.next(),
                    Self::receive_batch(&mut self.relay_datagrams_send, &mut self.pending_send, &mut send_datagrams_buf),
                ) => match io {
                    Direction::Read(msg) => {
                        read_first = false;
                        match msg {
                            None => break Err(e!(RunError::StreamClosedServer)),
                            Some(Err(err)) => break Err(e!(RunError::ClientStreamRead, err)),
                            Some(Ok(msg)) => {
                                self.handle_relay_msg(msg, &mut state);
                                ping_interval.reset();
                            }
                        }
                    }
                    Direction::Write(0) => break Ok(false),
                    Direction::Write(count) => {
                        read_first = true;
                        if let Some(at) = send_datagrams_buf.iter().filter(|item| item.live()).map(|item| item.queued_at).max() {
                            self.note_demand(at);
                        } else {
                            send_datagrams_buf.clear();
                            continue;
                        }
                        let metrics = self.metrics.clone();
                        let relay = self.url.clone();
                        let flush_start = Instant::now();
                        let packet_iter = send_datagrams_buf.drain(..).filter(RelaySendItem::live).map(|item| {
                            let datagrams = item.frame.datagrams();
                            trace_datagrams("relay-send", &relay, item.remote_endpoint, datagrams);
                            metrics.send_relay.inc_by(datagrams.contents.len() as _);
                            Ok(ClientToRelayMsg::Prepared(item.frame))
                        });
                        let mut packet_stream = n0_future::stream::iter(packet_iter);
                        let fut = client_sink.send_all(&mut packet_stream);
                        let result = self.run_sending(fut, &mut state, &mut client_stream).await;
                        relay_diagnostic(format_args!("flush relay={} count={count} elapsed_ms={} ok={}",
                            self.url.host_str().unwrap_or_default(), flush_start.elapsed().as_millis(), result.is_ok()));
                        result?;
                    }
                }
            }
        };

        if res.is_ok() {
            self.run_closing(client_sink.close()).await;
        }

        res.map_err(|err| state.map_err(err))
    }

    /// Closes the relay connection, answering priority messages until it closes or
    /// [`CLOSE_TIMEOUT`] passes.
    async fn run_closing(&mut self, close: impl Future<Output = Result<(), RunError>>) {
        let mut close = pin!(time::timeout(CLOSE_TIMEOUT, close));
        loop {
            tokio::select! {
                biased;
                res = &mut close => {
                    match res {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => debug!("Failed to close client sink gracefully: {err:#}"),
                        Err(_) => debug!("Relay server did not close within {CLOSE_TIMEOUT:?}."),
                    }
                    return;
                }
                Some(msg) = self.prio_inbox.recv() => {
                    match msg {
                        ActiveRelayPrioMessage::HasEndpointRoute(_peer, sender) => {
                            sender.send(false).ok();
                        }
                    }
                }
            }
        }
    }

    fn handle_relay_msg(&mut self, msg: RelayToClientMsg, state: &mut ConnectedRelayState) {
        match msg {
            RelayToClientMsg::Datagrams {
                remote_endpoint_id,
                datagrams,
            } => {
                trace_datagrams("relay-receive", &self.url, remote_endpoint_id, &datagrams);
                trace!(len = datagrams.contents.len(), "received msg");
                // If this is a new sender, register a route for this peer.
                if state
                    .last_packet_src
                    .as_ref()
                    .map(|p| *p != remote_endpoint_id)
                    .unwrap_or(true)
                {
                    // Avoid map lookup with high throughput single peer.
                    state.last_packet_src = Some(remote_endpoint_id);
                    state.endpoints_present.insert(remote_endpoint_id);
                }

                if let Err(err) = self.relay_datagrams_recv.try_send(RelayRecvDatagram {
                    url: self.url.clone(),
                    src: remote_endpoint_id,
                    datagrams,
                }) {
                    relay_diagnostic(format_args!(
                        "receive-dropped relay={}",
                        self.url.host_str().unwrap_or_default()
                    ));
                    warn!("Dropping received relay packet: {err:#}");
                }
            }
            RelayToClientMsg::EndpointGone(endpoint_id) => {
                relay_diagnostic(format_args!(
                    "peer-gone relay={} peer={}",
                    self.url.host_str().unwrap_or_default(),
                    endpoint_id.fmt_short()
                ));
                state.endpoints_present.remove(&endpoint_id);
                if state.last_packet_src == Some(endpoint_id) {
                    state.last_packet_src = None;
                }
            }
            RelayToClientMsg::Ping(data) => state.pong_pending = Some(data),
            RelayToClientMsg::Pong(data) => {
                #[cfg(test)]
                {
                    if let Some((expected_data, sender)) = state.test_pong.take() {
                        if data == expected_data {
                            sender.send(()).ok();
                        } else {
                            state.test_pong = Some((expected_data, sender));
                        }
                    }
                }
                state.ping_tracker.pong_received(data);
                state.established = true;
            }
            RelayToClientMsg::Status(status) => match status {
                Status::Healthy => info!("Relay server reports: {status}"),
                Status::RateLimited => {
                    warn!("{status}");
                    // The relay sends this at most once per connection, but do not rely
                    // on the remote for the metric to count connections.
                    if !state.rate_limited {
                        state.rate_limited = true;
                        self.metrics.relay_conns_ratelimited.inc();
                    }
                }
                _ => warn!("Relay server reports problem: {status}"),
            },
            RelayToClientMsg::Restarting { .. } => {
                trace!("Ignoring {msg:?}")
            }
            // Deprecated variants, kept for backwards compatibility with older relay protocol versions.
            RelayToClientMsg::Health { problem } => {
                warn!("Relay server reports problem: {problem}");
            }
            _ => unreachable!(
                "got unknown RelayToClientMsg but iroh is released in sync with iroh-relay"
            ),
        }
    }

    /// Run the actor main loop while sending to the relay server.
    ///
    /// While sending the actor should not read any inboxes which will give it more things
    /// to send to the relay server.
    ///
    /// # Returns
    ///
    /// On `Err` the relay connection should be disconnected.  An `Ok` return means either
    /// the actor should shut down, consult the [`ActiveRelayActor::stop_token`] and
    /// [`ActiveRelayActor::inactive_timeout`] for this, or the send was successful.
    #[instrument(name = "tx", skip_all)]
    #[allow(clippy::result_large_err)]
    async fn run_sending<T>(
        &mut self,
        sending_fut: impl Future<Output = Result<T, RunError>>,
        state: &mut ConnectedRelayState,
        client_stream: &mut iroh_relay::client::ClientStream,
    ) -> Result<(), RelayConnectionError> {
        // we use the same time as for our ping interval
        let send_timeout = PING_INTERVAL;

        let mut timeout = pin!(time::sleep(send_timeout));
        let mut sending_fut = pin!(sending_fut);
        let mut read_first = true;
        let res = loop {
            tokio::select! {
                biased;
                _ = self.stop_token.cancelled() => {
                    break Ok(());
                }
                _ = &mut timeout => {
                    break Err(e!(RunError::SendTimeout));
                }
                msg = self.prio_inbox.recv() => {
                    let Some(msg) = msg else {
                        warn!("Priority inbox closed, shutdown.");
                        break Ok(());
                    };
                    match msg {
                        ActiveRelayPrioMessage::HasEndpointRoute(peer, sender) => {
                            let has_peer = state.endpoints_present.contains(&peer);
                            sender.send(has_peer).ok();
                        }
                    }
                }
                _ = state.ping_tracker.timeout() => {
                    break Err(e!(RunError::PingTimeout));
                }
                _ = &mut self.inactive_timeout, if !self.is_home_relay => {
                    break Ok(());
                }
                io = next_io(read_first, client_stream.next(), &mut sending_fut) => match io {
                    Direction::Write(result) => break result.map(|_| ()),
                    Direction::Read(None) => break Err(e!(RunError::StreamClosedServer)),
                    Direction::Read(Some(Err(err))) => break Err(e!(RunError::ClientStreamRead, err)),
                    Direction::Read(Some(Ok(msg))) => {
                        read_first = false;
                        self.handle_relay_msg(msg, state);
                    }
                }
            }
        };
        res.map_err(|err| state.map_err(err))
    }
}

/// Shared state when the [`ActiveRelayActor`] is connected to a relay server.
///
/// Common state between [`ActiveRelayActor::run_connected`] and
/// [`ActiveRelayActor::run_sending`].
#[derive(Debug)]
struct ConnectedRelayState {
    /// Tracks pings we have sent, awaits pong replies.
    ping_tracker: PingTracker,
    /// Endpoints which are reachable via this relay server.
    endpoints_present: BTreeSet<EndpointId>,
    /// The [`EndpointId`] from whom we received the last packet.
    ///
    /// This is to avoid a slower lookup in the [`ConnectedRelayState::endpoints_present`] map
    /// when we are only communicating to a single remote endpoint.
    last_packet_src: Option<EndpointId>,
    /// A pong we need to send ASAP.
    pong_pending: Option<[u8; 8]>,
    /// Whether the connection is to be considered established.
    ///
    /// This is set to `true` once a pong was received from the server.
    established: bool,
    /// Whether the relay reported that it is rate-limiting this connection.
    ///
    /// Used to count each affected connection only once.
    rate_limited: bool,
    #[cfg(test)]
    test_pong: Option<([u8; 8], oneshot::Sender<()>)>,
}

impl ConnectedRelayState {
    fn map_err(&self, error: RunError) -> RelayConnectionError {
        if self.established {
            e!(RelayConnectionError::Established, error)
        } else {
            e!(RelayConnectionError::Handshake, error)
        }
    }
}

#[derive(Debug)]
pub(super) enum RelayActorMessage {
    ResolveSendRoute {
        url: RelayUrl,
        remote_endpoint: EndpointId,
        exact: Option<Arc<super::super::RelayBootstrap>>,
        reply: oneshot::Sender<Option<RelaySendRoute>>,
    },
    MaybeCloseRelaysOnRebind,
    NetworkChange {
        report: Report,
    },
    /// Trigger an immediate health check on all relay connections.
    ///
    /// Sent after a major network change to detect broken connections faster
    /// using RTT-based timeouts instead of the default 5s ping timeout.
    CheckConnectionAfterNetworkChange,
}

#[derive(Debug)]
pub(super) struct RelaySendRoute {
    pub(super) url: RelayUrl,
    pub(super) queue: mpsc::Sender<RelaySendItem>,
    pub(super) unavailable: watch::Receiver<bool>,
}

#[derive(Debug, Clone)]
pub(crate) struct RelaySendItem {
    /// The destination relay URL is part of the QUIC multipath binding.
    pub(crate) url: RelayUrl,
    /// The destination for the datagrams.
    pub(crate) remote_endpoint: EndpointId,
    /// One or more datagrams to send.
    pub(super) frame: relay::protos::relay::PreparedDatagrams,
    pub(super) queued_at: Instant,
    /// A scoped bootstrap attempt must send through its own relay.
    pub(crate) exact: Option<Arc<super::super::RelayBootstrap>>,
}

impl RelaySendItem {
    fn live(&self) -> bool {
        !self.relay_released() && self.queued_at.elapsed() < UNDELIVERABLE_DATAGRAM_TIMEOUT
    }

    #[cfg(test)]
    fn test(url: RelayUrl, remote_endpoint: EndpointId, data: Datagrams) -> Self {
        Self {
            url,
            remote_endpoint,
            frame: relay::protos::relay::PreparedDatagrams::new(
                remote_endpoint,
                data.ecn,
                data.segment_size,
                &data.contents,
            ),
            exact: None,
            queued_at: Instant::now(),
        }
    }

    fn relay_released(&self) -> bool {
        self.exact
            .as_ref()
            .is_some_and(|route| route.released.load(Ordering::Acquire))
    }
}

/// Cooldown window before a failed higher-priority Home Relay may be promoted
/// back over an active fallback relay (cleared immediately on config/token
/// hot-reload).
const HOME_FAILOVER_COOLDOWN: Duration = Duration::from_secs(30);

pub(super) struct RelayActor {
    config: Config,
    /// Queue on which to put received datagrams.
    relay_datagram_recv_queue: mpsc::Sender<RelayRecvDatagram>,
    /// The actors managing each currently used relay server.
    ///
    /// These actors will exit when they have any inactivity.  Otherwise they will keep
    /// trying to maintain a connection to the relay server as needed.
    active_relays: BTreeMap<RelayUrl, ActiveRelayHandle>,
    /// URLs currently configured in `config.relay_map`, used to distinguish an
    /// explicit `remove_relay` from an on-demand peer relay outside the local map.
    known_relay_urls: BTreeSet<RelayUrl>,
    /// Last seen auth tokens for configured relays, used to detect hot token
    /// updates even after an `ActiveRelayActor` has already exited on `AuthDenied`.
    known_relay_tokens: BTreeMap<RelayUrl, Option<RelayAuthToken>>,
    /// Failed home relay timestamps for bounded failover cooldown hysteresis.
    failed_homes: BTreeMap<RelayUrl, Instant>,
    /// Most recent allowed relay candidate reported by net_report, used to resume
    /// Home Relay selection if `home_relay_signaling_enabled` is toggled back on.
    last_report_home: Option<RelayUrl>,
    /// The tasks for the [`ActiveRelayActor`]s in `active_relays` above.
    active_relay_tasks: JoinSet<()>,
    cancel_token: CancellationToken,
}

#[derive(Debug, Clone)]
pub(crate) struct Config {
    pub initial_home: Option<RelayUrl>,
    pub resource_policy: crate::endpoint::RelayResourcePolicy,
    pub my_relay: HomeRelayWatch,
    pub secret_key: SecretKey,
    #[cfg(not(wasm_browser))]
    pub dns_resolver: DnsResolver,
    /// Proxy
    pub proxy_url: Option<Url>,
    /// Minimum relay protocol version allowed during negotiation for all relay connections.
    pub min_protocol_version: crate::RelayProtocolVersion,
    /// If the last net_report report, reports IPv6 to be available.
    pub ipv6_reported: Arc<AtomicBool>,
    pub tls_config: rustls::ClientConfig,
    pub metrics: Arc<SocketMetrics>,
    /// Per-relay configuration. Consulted when starting a connection to
    /// look up the auth token and any future per-relay options.
    pub relay_map: RelayMap,
}

/// Connection state of the home relay.
///
/// Published via [`HomeRelayWatch`] so that [`Endpoint::online`] and the public
/// [`Endpoint::home_relay_status`] watcher can observe the connection state.
/// This type is `pub(crate)`; the public surface lives on
/// [`crate::endpoint::RelayStatus`], and this enum is intentionally free to
/// evolve without affecting the public API.
///
/// [`Endpoint::online`]: crate::Endpoint::online
/// [`Endpoint::home_relay_status`]: crate::Endpoint::home_relay_status
#[derive(Debug, Clone)]
pub(crate) enum RelayConnectionState {
    /// Dialing or performing the relay handshake.
    Connecting,
    /// Connected and handshaked.
    Connected,
    /// Not connected. Either the connection was lost after having been
    /// established, or an attempt to connect failed.
    ///
    /// `last_failure` carries the most recent connection failure, if any. The
    /// initial transition into this state (before any attempt has produced
    /// an error) carries `None`.
    ///
    /// The `Arc` is compared by pointer identity: each new failure produces
    /// a fresh allocation, so the watcher fires on every new error.
    Disconnected {
        last_failure: Option<Arc<RelayConnectionFailure>>,
    },
}

impl RelayConnectionState {
    pub(crate) fn is_connected(&self) -> bool {
        matches!(self, Self::Connected)
    }

    pub(crate) fn last_failure(&self) -> Option<&RelayConnectionFailure> {
        match self {
            Self::Disconnected { last_failure } => last_failure.as_deref(),
            _ => None,
        }
    }
}

impl PartialEq for RelayConnectionState {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Connecting, Self::Connecting) | (Self::Connected, Self::Connected) => true,
            (Self::Disconnected { last_failure: a }, Self::Disconnected { last_failure: b }) => {
                match (a, b) {
                    (None, None) => true,
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    _ => false,
                }
            }
            _ => false,
        }
    }
}

impl Eq for RelayConnectionState {}

/// A failed attempt to connect to a relay server, or a lost connection.
///
/// Contains the type-erased error, together with whatever we could classify from it
/// while the concrete error type was still at hand.
#[derive(Debug)]
pub(crate) struct RelayConnectionFailure {
    error: AnyError,
    kind: FailureKind,
}

/// Classifies the failures that retrying usually won't fix.
#[derive(Debug)]
enum FailureKind {
    /// The relay server denied our authentication.
    AuthDenied { reason: String },
    /// The relay server supports none of the protocol versions we offered.
    NoCommonProtocolVersion,
    /// Anything else, such as network errors.
    Other,
}

impl RelayConnectionFailure {
    fn new(error: RelayConnectionError) -> Self {
        Self {
            kind: FailureKind::of(&error),
            error: AnyError::from(error),
        }
    }

    /// Returns the type-erased error.
    pub(crate) fn error(&self) -> &AnyError {
        &self.error
    }

    /// Returns the reason if the relay server denied our authentication.
    pub(crate) fn auth_denied_reason(&self) -> Option<&str> {
        match &self.kind {
            FailureKind::AuthDenied { reason } => Some(reason),
            _ => None,
        }
    }

    /// Returns whether the relay server supports none of the protocol versions we offered.
    pub(crate) fn is_protocol_incompatible(&self) -> bool {
        matches!(self.kind, FailureKind::NoCommonProtocolVersion)
    }
}

impl FailureKind {
    fn of(error: &RelayConnectionError) -> Self {
        let RelayConnectionError::Dial {
            source: DialError::Connect { source, .. },
            ..
        } = error
        else {
            return Self::Other;
        };
        match source {
            ConnectError::Handshake {
                source: handshake::Error::ServerDeniedAuth { reason, .. },
                ..
            } => Self::AuthDenied {
                reason: reason.clone(),
            },
            ConnectError::NoCommonProtocolVersion { .. } => Self::NoCommonProtocolVersion,
            _ => Self::Other,
        }
    }
}

/// Shared watchable for the home relay URL and connection status.
///
/// Owned by [`RelayActor`] and cloned into each [`ActiveRelayActor`].
///
/// # Write discipline
///
/// The [`RelayActor`] writes the URL (via [`Self::set`] and [`Self::clear`]).
/// Each [`ActiveRelayActor`] updates only the status (via [`Self::set_status`]),
/// which guards against stale writes: if another relay has become home since this actor
/// was designated, the write is silently dropped.
#[derive(Debug, Clone)]
pub(crate) struct HomeRelayWatch {
    inner: Watchable<Option<RelayStatus>>,
    all: Watchable<BTreeMap<RelayUrl, RelayStatus>>,
    relay_map_updates: Arc<watch::Sender<u64>>,
    signaling_enabled: Arc<AtomicBool>,
}

impl Default for HomeRelayWatch {
    fn default() -> Self {
        let (relay_map_updates, _) = watch::channel(0u64);
        Self {
            inner: Watchable::new(None),
            all: Watchable::new(BTreeMap::new()),
            relay_map_updates: Arc::new(relay_map_updates),
            signaling_enabled: Arc::new(AtomicBool::new(true)),
        }
    }
}

impl HomeRelayWatch {
    /// Set the home relay URL and status. Used by [`RelayActor`] on relay changes.
    fn set(&self, url: RelayUrl, state: RelayConnectionState) {
        let mut all = self.all.get();
        let preserve_connected = all
            .get(&url)
            .is_some_and(RelayStatus::is_connected)
            && matches!(state, RelayConnectionState::Connecting);
        if !preserve_connected {
            all.insert(url.clone(), RelayStatus::new(url.clone(), state.clone()));
            let _ = self.all.set(all);
        }
        let _ = self.inner.set(Some(RelayStatus::new(url, state)));
    }

    /// Clear the home relay (no preferred relay). Used by [`RelayActor`].
    fn clear(&self) {
        let _ = self.inner.set(None);
    }

    /// Update the status for `url` in the per-relay snapshot, and in the home relay
    /// watchable only if `url` is still the current home relay.
    ///
    /// This is the only write method [`ActiveRelayActor`] should use. It prevents a
    /// demoted actor from overwriting a newer home relay's status: the [`RelayActor`]
    /// updates the URL in the watchable *before* sending `SetHomeRelay(false)`, so by
    /// the time the old actor tries to write, the URL no longer matches.
    fn set_status(&self, url: &RelayUrl, state: RelayConnectionState) {
        let status = RelayStatus::new(url.clone(), state);
        let mut all = self.all.get();
        all.insert(url.clone(), status.clone());
        let _ = self.all.set(all);
        if self.inner.get().as_ref().map(RelayStatus::url) == Some(url) {
            let _ = self.inner.set(Some(status));
        }
    }

    /// Remove a deleted or disallowed relay from the per-relay status snapshot.
    fn remove(&self, url: &RelayUrl) {
        let mut all = self.all.get();
        if all.remove(url).is_some() {
            let _ = self.all.set(all);
        }
    }

    fn get(&self) -> Option<RelayStatus> {
        self.inner.get()
    }

    pub(crate) fn watch(&self) -> n0_watcher::Direct<Option<RelayStatus>> {
        self.inner.watch()
    }

    pub(crate) fn watch_all(&self) -> n0_watcher::Direct<BTreeMap<RelayUrl, RelayStatus>> {
        self.all.watch()
    }

    pub(crate) fn notify_relay_map_change(&self) {
        self.relay_map_updates
            .send_modify(|seq| *seq = seq.wrapping_add(1));
    }

    pub(crate) fn signaling_enabled(&self) -> bool {
        self.signaling_enabled
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn set_signaling_enabled(&self, enabled: bool) {
        let prev = self
            .signaling_enabled
            .swap(enabled, std::sync::atomic::Ordering::AcqRel);
        if prev != enabled {
            self.notify_relay_map_change();
        }
    }

    fn subscribe_relay_map_change(&self) -> watch::Receiver<u64> {
        self.relay_map_updates.subscribe()
    }
}

struct RelayMapSyncResult {
    removed: Vec<RelayUrl>,
    updated_urls: Vec<RelayUrl>,
    home_removed: bool,
}

impl RelayActor {
    pub(super) fn new(
        config: Config,
        relay_datagram_recv_queue: mpsc::Sender<RelayRecvDatagram>,
        cancel_token: CancellationToken,
    ) -> Self {
        let known_relay_urls: BTreeSet<RelayUrl> = config.relay_map.urls();
        let known_relay_tokens: BTreeMap<RelayUrl, Option<RelayAuthToken>> = known_relay_urls
            .iter()
            .map(|url| {
                let tok = RelayAuthToken::from_opt(
                    config
                        .relay_map
                        .get(url)
                        .and_then(|cfg| cfg.auth_token.clone()),
                );
                (url.clone(), tok)
            })
            .collect();
        Self {
            config,
            relay_datagram_recv_queue,
            active_relays: Default::default(),
            known_relay_urls,
            known_relay_tokens,
            failed_homes: BTreeMap::new(),
            last_report_home: None,
            active_relay_tasks: JoinSet::new(),
            cancel_token,
        }
    }

    fn home_relay_signaling_enabled(&self) -> bool {
        self.config.my_relay.signaling_enabled()
    }

    fn relay_transport_allowed(&self, url: &RelayUrl) -> bool {
        self.config
            .resource_policy
            .allows(url, crate::endpoint::RelayResourceUse::DataRelay)
            || self
                .config
                .resource_policy
                .allows(url, crate::endpoint::RelayResourceUse::Signaling)
    }

    fn signaling_rank(&self, url: &RelayUrl) -> usize {
        self.config
            .resource_policy
            .signaling_priority(url)
            .unwrap_or(usize::MAX)
    }

    fn is_in_failover_cooldown(&self, url: &RelayUrl, now: Instant) -> bool {
        self.failed_homes
            .get(url)
            .is_some_and(|failed_at| now.saturating_duration_since(*failed_at) < HOME_FAILOVER_COOLDOWN)
    }

    fn prune_expired_failed_homes(&mut self, now: Instant) {
        self.failed_homes
            .retain(|_, failed_at| now.saturating_duration_since(*failed_at) < HOME_FAILOVER_COOLDOWN);
    }

    /// Returns the shortest remaining cooldown among failed relays whose
    /// signaling priority group strictly outranks `current_url`.
    fn next_higher_priority_cooldown(&self, current_url: &RelayUrl, now: Instant) -> Option<Duration> {
        let cur_rank = self.signaling_rank(current_url);
        self.failed_homes
            .iter()
            .filter(|(url, _)| {
                *url != current_url
                    && self.config.relay_map.contains(url)
                    && self.relay_transport_allowed(url)
                    && self.signaling_rank(url) < cur_rank
            })
            .filter_map(|(_, failed_at)| {
                HOME_FAILOVER_COOLDOWN.checked_sub(now.saturating_duration_since(*failed_at))
            })
            .min()
    }

    /// Select the next allowed relay from `relay_map`, strictly respecting
    /// `signaling` priority groups first and preferring `DataRelay` over
    /// signaling-only relays within the same group.
    fn pick_allowed_relay(&self, now: Instant) -> Option<RelayUrl> {
        let mut candidates: Vec<(usize, bool, usize, RelayUrl)> = self
            .config
            .relay_map
            .urls::<Vec<_>>()
            .into_iter()
            .enumerate()
            .filter(|(_, url)| {
                !self.is_in_failover_cooldown(url, now) && self.relay_transport_allowed(url)
            })
            .map(|(idx, url)| {
                let rank = self.signaling_rank(&url);
                let not_data = !self
                    .config
                    .resource_policy
                    .allows(&url, crate::endpoint::RelayResourceUse::DataRelay);
                (rank, not_data, idx, url)
            })
            .collect();
        candidates.sort_by_key(|(rank, not_data, idx, _)| (*rank, *not_data, *idx));
        candidates.into_iter().next().map(|(_, _, _, url)| url)
    }

    fn build_home_failover_backoff() -> impl Backoff {
        ExponentialBuilder::new()
            .with_min_delay(Duration::from_millis(500))
            .with_max_delay(PING_INTERVAL / 2)
            .with_jitter()
            .without_max_times()
            .build()
    }

    pub(super) async fn run(mut self, mut receiver: mpsc::Receiver<RelayActorMessage>) {
        let mut home_retry = std::pin::pin!(MaybeFuture::None);
        let mut home_backoff = Self::build_home_failover_backoff();
        let mut home_status = self.config.my_relay.watch();
        let mut relay_map_updates = self.config.my_relay.subscribe_relay_map_change();

        // Independent observation permission must not be a prerequisite for
        // registering an allowed relay. Reports may improve it later.
        if self.home_relay_signaling_enabled()
            && let Some(url) = self.config.initial_home.clone()
        {
            self.config
                .my_relay
                .set(url.clone(), RelayConnectionState::Connecting);
            self.set_home_relay(Some(url)).await;
        }

        loop {
            tokio::select! {
                biased;
                _ = self.cancel_token.cancelled() => {
                    debug!("shutting down");
                    break;
                }
                Ok(()) = relay_map_updates.changed() => {
                    let now = Instant::now();
                    let sync = self.on_relay_map_change().await;
                    for url in sync.removed.iter().chain(&sync.updated_urls) {
                        self.failed_homes.remove(url);
                    }
                    self.prune_expired_failed_homes(now);
                    if !self.home_relay_signaling_enabled() {
                        home_retry.as_mut().set_none();
                        home_backoff = Self::build_home_failover_backoff();
                        if self.config.my_relay.get().is_some() {
                            self.config.my_relay.clear();
                            self.set_home_relay(None).await;
                        }
                        continue;
                    }
                    if sync.home_removed || !sync.updated_urls.is_empty() {
                        home_retry.as_mut().set_none();
                        home_backoff = Self::build_home_failover_backoff();
                    }
                    if sync.home_removed {
                        if let Some(next) = self.pick_allowed_relay(now) {
                            self.config
                                .my_relay
                                .set(next.clone(), RelayConnectionState::Connecting);
                            self.set_home_relay(Some(next)).await;
                        } else {
                            self.config.my_relay.clear();
                            self.set_home_relay(None).await;
                        }
                    } else if let Some(status) = self.config.my_relay.get() {
                        let best_allowed = self.pick_allowed_relay(now);
                        let higher_priority_available = best_allowed
                            .as_ref()
                            .filter(|candidate| {
                                *candidate != status.url()
                                    && self.signaling_rank(candidate)
                                        < self.signaling_rank(status.url())
                            })
                            .cloned();
                        if let Some(promoted) = higher_priority_available {
                            self.config
                                .my_relay
                                .set(promoted.clone(), RelayConnectionState::Connecting);
                            self.set_home_relay(Some(promoted)).await;
                        } else if status.last_error().is_some() {
                            if sync
                                .updated_urls
                                .iter()
                                .any(|url| *url == *status.url() && self.relay_transport_allowed(url))
                            {
                                let retry_url = status.url().clone();
                                self.config
                                    .my_relay
                                    .set(retry_url.clone(), RelayConnectionState::Connecting);
                                self.set_home_relay(Some(retry_url)).await;
                            } else if let Some(candidate) = sync
                                .updated_urls
                                .iter()
                                .find(|url| **url != *status.url() && self.relay_transport_allowed(url))
                            {
                                self.config
                                    .my_relay
                                    .set(candidate.clone(), RelayConnectionState::Connecting);
                                self.set_home_relay(Some(candidate.clone())).await;
                            }
                        }
                    } else {
                        let resumed = if self.config.resource_policy.independent_uses
                            || self.config.initial_home.is_some()
                        {
                            self.pick_allowed_relay(now)
                        } else {
                            self.last_report_home
                                .as_ref()
                                .filter(|url| {
                                    self.config.relay_map.contains(url)
                                        && self.relay_transport_allowed(url)
                                        && !self.is_in_failover_cooldown(url, now)
                                })
                                .cloned()
                                .or_else(|| self.pick_allowed_relay(now))
                        };
                        if let Some(next) = resumed {
                            self.config
                                .my_relay
                                .set(next.clone(), RelayConnectionState::Connecting);
                            self.set_home_relay(Some(next)).await;
                        }
                    }
                }
                _ = home_status.updated(), if self.config.initial_home.is_some() || self.config.my_relay.get().is_some() => {
                    if !self.home_relay_signaling_enabled() {
                        home_retry.as_mut().set_none();
                        continue;
                    }
                    let now = Instant::now();
                    self.prune_expired_failed_homes(now);
                    if let Some(status) = home_status.get() {
                        if status.is_connected() {
                            self.failed_homes.remove(status.url());
                            home_backoff = Self::build_home_failover_backoff();
                            if let Some(cooldown_left) = self.next_higher_priority_cooldown(status.url(), now) {
                                // Schedule a single promotion probe once the
                                // higher-priority relay's failover cooldown ends.
                                home_retry.as_mut().set_future(time::sleep(cooldown_left));
                            } else {
                                home_retry.as_mut().set_none();
                            }
                        } else if status.last_error().is_some()
                            && !self.is_in_failover_cooldown(status.url(), now)
                        {
                            self.failed_homes.insert(status.url().clone(), now);
                            let next = self.pick_allowed_relay(now);
                            if let Some(url) = next {
                                self.config.my_relay.set(url.clone(), RelayConnectionState::Connecting);
                                self.set_home_relay(Some(url)).await;
                            } else if home_retry.is_none() && let Some(delay) = home_backoff.next() {
                                // Every allowed entry failed. Reuse the selected
                                // stack's bounded relay backoff, not a tight
                                // home-switch loop over already failed handles.
                                home_retry.as_mut().set_future(time::sleep(delay));
                            }
                        }
                    }
                }
                _ = &mut home_retry, if home_retry.is_some() => {
                    home_retry.as_mut().set_none();
                    if !self.home_relay_signaling_enabled() {
                        continue;
                    }
                    let now = Instant::now();
                    self.prune_expired_failed_homes(now);
                    let cur_url = self.config.my_relay.get().map(|s| s.url().clone());
                    let cur_connected = self
                        .config
                        .my_relay
                        .get()
                        .is_some_and(|s| s.is_connected());
                    if cur_connected {
                        // Promotion check after a higher-priority relay exited cooldown.
                        if let Some(cur) = cur_url
                            && let Some(candidate) = self.pick_allowed_relay(now)
                            && candidate != cur
                            && self.signaling_rank(&candidate) < self.signaling_rank(&cur)
                        {
                            self.config.my_relay.set(candidate.clone(), RelayConnectionState::Connecting);
                            self.set_home_relay(Some(candidate)).await;
                        }
                    } else {
                        // All relays previously failed; clear cooldowns to retry from top priority.
                        self.failed_homes.clear();
                        if let Some(url) = self.pick_allowed_relay(now) {
                            self.config.my_relay.set(url.clone(), RelayConnectionState::Connecting);
                            self.set_home_relay(Some(url)).await;
                        }
                    }
                }
                Some(res) = self.active_relay_tasks.join_next() => {
                    log_active_relay_task_result(res);
                    self.reap_active_relays();
                }
                msg = receiver.recv() => {
                    let Some(msg) = msg else {
                        debug!("Inbox dropped, shutting down.");
                        break;
                    };
                    let cancel_token = self.cancel_token.child_token();
                    cancel_token.run_until_cancelled(self.handle_msg(msg)).await;
                }
            }
        }

        // try shutdown
        if time::timeout(Duration::from_secs(3), self.close_all_active_relays())
            .await
            .is_err()
        {
            warn!("Failed to shut down all ActiveRelayActors");
        }
    }

    async fn handle_msg(&mut self, msg: RelayActorMessage) {
        match msg {
            RelayActorMessage::ResolveSendRoute {
                url,
                remote_endpoint,
                exact,
                reply,
            } => {
                if !reply.is_closed() {
                    let route = self.resolve_send_route(url, remote_endpoint, exact).await;
                    let _ = reply.send(route);
                }
            }
            RelayActorMessage::NetworkChange { report } => {
                self.on_network_change(report).await;
            }
            RelayActorMessage::MaybeCloseRelaysOnRebind => {
                self.maybe_close_relays_on_rebind().await;
            }
            RelayActorMessage::CheckConnectionAfterNetworkChange => {
                self.check_connection_after_network_change().await;
            }
        }
    }

    /// Resolve a queue without waiting for its datagram capacity. Senders poll
    /// that actual queue directly, so a full relay cannot block another relay.
    async fn resolve_send_route(
        &mut self,
        url: RelayUrl,
        remote_endpoint: EndpointId,
        exact: Option<Arc<super::super::RelayBootstrap>>,
    ) -> Option<RelaySendRoute> {
        if exact
            .as_ref()
            .is_some_and(|route| route.released.load(Ordering::Acquire))
        {
            return None;
        }
        let start = Instant::now();
        // Multipath QUIC binds each PathId 1:1 to a specific (RelayUrl, EndpointId) four-tuple.
        // Substituting a different active relay here causes consecutive packets on the same
        // PathId to arrive from alternating relays, triggering continuous QUIC path migration
        // and PathEvent::Opened storms while evicting RelayTransport::SendRoute every packet.
        let _ = remote_endpoint;
        let handle = self
            .active_relay_handle(url.clone())
            .map(|handle| (url.clone(), handle));
        if let Some(route) = &exact
            && let Some(watch) = route.watch_unavailable.lock().unwrap().take()
            && let Some((_, handle)) = &handle
        {
            let _ = watch.send(handle.unavailable.clone());
        }
        let Some((actual_url, handle)) = handle else {
            warn!(?url, "Dropped datagram(s): relay resource is forbidden.");
            return None;
        };
        if start.elapsed() >= Duration::from_millis(10) {
            relay_diagnostic(format_args!(
                "route-lookup-slow relay={} elapsed_ms={}",
                url.host_str().unwrap_or_default(),
                start.elapsed().as_millis()
            ));
        }
        Some(RelaySendRoute {
            url: actual_url,
            queue: handle.datagrams_send_queue,
            unavailable: handle.unavailable,
        })
    }

    async fn on_relay_map_change(&mut self) -> RelayMapSyncResult {
        let current_urls: BTreeSet<RelayUrl> = self.config.relay_map.urls();
        let prev_known = std::mem::replace(&mut self.known_relay_urls, current_urls.clone());
        let mut removed_set: BTreeSet<RelayUrl> = prev_known
            .difference(&current_urls)
            .cloned()
            .collect();
        for url in self.active_relays.keys() {
            if !self.relay_transport_allowed(url) {
                removed_set.insert(url.clone());
            }
        }
        let current_home = self.config.my_relay.get().map(|status| status.url().clone());
        let mut home_removed = false;
        let removed: Vec<RelayUrl> = removed_set.into_iter().collect();
        for url in &removed {
            if current_home.as_ref() == Some(url) {
                home_removed = true;
            }
            if let Some(handle) = self.active_relays.remove(url) {
                handle.stop_token.cancel();
            }
            self.config.my_relay.remove(url);
        }

        let mut updated_urls: Vec<RelayUrl> = current_urls
            .difference(&prev_known)
            .filter(|url| self.relay_transport_allowed(url))
            .cloned()
            .collect();
        self.known_relay_tokens
            .retain(|url, _| current_urls.contains(url));
        for url in &current_urls {
            let new_token = RelayAuthToken::from_opt(
                self.config
                    .relay_map
                    .get(url)
                    .and_then(|cfg| cfg.auth_token.clone()),
            );
            let prev_token = self.known_relay_tokens.insert(url.clone(), new_token.clone());
            if prev_token.as_ref() != Some(&new_token)
                && self.relay_transport_allowed(url)
                && !updated_urls.contains(url)
            {
                updated_urls.push(url.clone());
            }
        }
        let mut token_updates = Vec::new();
        for (url, handle) in &mut self.active_relays {
            let new_token = RelayAuthToken::from_opt(
                self.config
                    .relay_map
                    .get(url)
                    .and_then(|cfg| cfg.auth_token.clone()),
            );
            if new_token != handle.auth_token {
                handle.auth_token = new_token.clone();
                if !updated_urls.contains(url) {
                    updated_urls.push(url.clone());
                }
                token_updates.push((handle.inbox_addr.clone(), new_token));
            }
        }
        if !token_updates.is_empty() {
            n0_future::join_all(token_updates.into_iter().map(|(inbox, token)| async move {
                let _ = inbox.send(ActiveRelayMessage::UpdateAuthToken(token)).await;
            }))
            .await;
        }
        if !removed.is_empty() {
            self.log_active_relay();
        }
        RelayMapSyncResult {
            removed,
            updated_urls,
            home_removed,
        }
    }

    async fn on_network_change(&mut self, report: Report) {
        let now = Instant::now();
        self.prune_expired_failed_homes(now);
        let prev = self.config.my_relay.get();
        let prev_url = prev.as_ref().map(RelayStatus::url);

        // Pick the best eligible non-cooling candidate from the report,
        // respecting signaling priority groups first and latency within a group.
        let report_candidate = report
            .preferred_relay
            .filter(|url| {
                self.relay_transport_allowed(url) && !self.is_in_failover_cooldown(url, now)
            })
            .or_else(|| {
                let mut best: Option<(usize, Duration, RelayUrl)> = None;
                for (_, url, latency) in report.relay_latency.iter() {
                    if !self.relay_transport_allowed(url)
                        || self.is_in_failover_cooldown(url, now)
                    {
                        continue;
                    }
                    let rank = self.signaling_rank(url);
                    let replace = match &best {
                        None => true,
                        Some((best_rank, best_lat, _)) => {
                            rank < *best_rank || (rank == *best_rank && latency < *best_lat)
                        }
                    };
                    if replace {
                        best = Some((rank, latency, url.clone()));
                    }
                }
                best.map(|(_, _, url)| url)
            });
        self.last_report_home = report_candidate.clone();
        if !self.home_relay_signaling_enabled() {
            if self.config.my_relay.get().is_some() {
                self.config.my_relay.clear();
                self.set_home_relay(None).await;
            }
            return;
        }

        let prev_active = prev.as_ref().filter(|status| {
            (status.is_connected() || status.is_connecting())
                && self.config.relay_map.contains(status.url())
                && self.relay_transport_allowed(status.url())
                && !self.is_in_failover_cooldown(status.url(), now)
        });

        let preferred = match (report_candidate, prev_active) {
            // Never demote a higher-priority Home Relay that is already
            // connected or actively handshaking just because a lower-priority
            // relay answered QAD/HTTPS probes first (e.g. an official QAD
            // observer replying before a non-QAD custom tunnel relay finishes
            // its WebSocket handshake). If the higher-priority relay fails,
            // `home_status.updated()` records the failure and fails over.
            (Some(candidate), Some(active))
                if self.signaling_rank(active.url()) < self.signaling_rank(&candidate) =>
            {
                Some(active.url().clone())
            }
            (Some(candidate), _) => Some(candidate),
            (None, Some(active)) if self.config.initial_home.is_some() => {
                Some(active.url().clone())
            }
            (None, _) => self.config.initial_home.clone().and_then(|_| {
                self.pick_allowed_relay(now)
            }),
        };
        if preferred.as_ref() == prev_url {
            // No change.
            return;
        }

        if let Some(relay_url) = preferred {
            self.config.metrics.relay_home_change.inc();

            // On change, notify all currently connected relay servers and
            // start connecting to our home relay if we are not already.
            info!("home is now relay {}, was {:?}", relay_url, prev_url);
            // Publish `Connecting` initially. If an `ActiveRelayActor` already
            // exists for this URL it will republish its actual status (e.g.
            // `Connected`) when it receives the `SetHomeRelay(true)` message
            // sent below.
            self.config
                .my_relay
                .set(relay_url.clone(), RelayConnectionState::Connecting);
            self.set_home_relay(Some(relay_url)).await;
        } else {
            self.config.my_relay.clear();
            self.set_home_relay(None).await;
        }
    }

    async fn set_home_relay(&mut self, home_url: Option<RelayUrl>) {
        let home_url_ref = home_url.as_ref();
        n0_future::join_all(self.active_relays.iter().map(|(url, handle)| async move {
            let is_preferred = Some(url) == home_url_ref;
            handle
                .inbox_addr
                .send(ActiveRelayMessage::SetHomeRelay(is_preferred))
                .await
                .ok()
        }))
        .await;
        // Ensure we have an ActiveRelayActor for the current home relay.
        if let Some(home_url) = home_url {
            self.active_relay_handle(home_url);
        }
    }

    /// Returns the handle of the [`ActiveRelayActor`].
    fn active_relay_handle(&mut self, url: RelayUrl) -> Option<ActiveRelayHandle> {
        // Mandatory final resource check: neither RelayMap nor the requested
        // candidate URL is an allowlist for the actor's substituted route.
        if !self.relay_transport_allowed(&url) {
            return None;
        }
        match self.active_relays.get(&url) {
            Some(e) => Some(e.clone()),
            None => {
                let handle = self.start_active_relay(url.clone());
                if Some(&url) == self.config.my_relay.get().as_ref().map(RelayStatus::url)
                    && let Err(err) = handle
                        .inbox_addr
                        .try_send(ActiveRelayMessage::SetHomeRelay(true))
                {
                    error!("Home relay not set, send to new actor failed: {err:#}.");
                }
                self.active_relays.insert(url, handle.clone());
                self.log_active_relay();
                Some(handle)
            }
        }
    }

    fn start_active_relay(&mut self, url: RelayUrl) -> ActiveRelayHandle {
        debug!(?url, "Adding relay connection");

        let auth_token = RelayAuthToken::from_opt(
            self.config
                .relay_map
                .get(&url)
                .and_then(|cfg| cfg.auth_token.clone()),
        );
        let connection_opts = RelayConnectionOptions {
            secret_key: self.config.secret_key.clone(),
            #[cfg(not(wasm_browser))]
            dns_resolver: self.config.dns_resolver.clone(),
            proxy_url: self.config.proxy_url.clone(),
            min_protocol_version: self.config.min_protocol_version,
            prefer_ipv6: self.config.ipv6_reported.clone(),
            tls_config: self.config.tls_config.clone(),
            auth_token,
        };

        // TODO: Replace 64 with PER_CLIENT_SEND_QUEUE_DEPTH once that's unused
        let (send_datagram_tx, send_datagram_rx) = mpsc::channel(64);
        let (prio_inbox_tx, prio_inbox_rx) = mpsc::channel(32);
        let (inbox_tx, inbox_rx) = mpsc::channel(64);
        let (unavailable, relay_status) = watch::channel(false);
        let stop_token = self.cancel_token.child_token();
        let stored_auth_token = connection_opts.auth_token.clone();
        let span = info_span!("active-relay", %url);
        let opts = ActiveRelayActorOptions {
            url,
            prio_inbox_: prio_inbox_rx,
            inbox: inbox_rx,
            relay_datagrams_send: send_datagram_rx,
            relay_datagrams_recv: self.relay_datagram_recv_queue.clone(),
            connection_opts,
            stop_token: stop_token.clone(),
            metrics: self.config.metrics.clone(),
            my_relay: self.config.my_relay.clone(),
            unavailable,
        };
        let actor = ActiveRelayActor::new(opts);
        self.active_relay_tasks.spawn(
            async move {
                actor.run().await;
            }
            .instrument(span),
        );
        let handle = ActiveRelayHandle {
            prio_inbox_addr: prio_inbox_tx,
            inbox_addr: inbox_tx,
            datagrams_send_queue: send_datagram_tx,
            unavailable: relay_status,
            stop_token,
            auth_token: stored_auth_token,
        };
        self.log_active_relay();
        handle
    }

    /// Triggers an immediate health check on all relay connections after a network change.
    async fn check_connection_after_network_change(&mut self) {
        self.send_check_connection().await;
    }

    /// Closes the relay connections not originating from a local IP address.
    ///
    /// Called in response to a rebind, any relay connection originating from an address
    /// that's not known to be currently a local IP address should be closed.  All the other
    /// relay connections are pinged.
    async fn maybe_close_relays_on_rebind(&mut self) {
        self.send_check_connection().await;
        self.log_active_relay();
    }

    /// Sends a [`ActiveRelayMessage::CheckConnection`] to all active relays with current
    /// local IPs.
    async fn send_check_connection(&self) {
        #[cfg(not(wasm_browser))]
        let ifs = interfaces::State::new().await;
        #[cfg(not(wasm_browser))]
        let local_ips: Vec<_> = ifs
            .interfaces
            .values()
            .flat_map(|netif| netif.addrs())
            .map(|ipnet| ipnet.addr())
            .collect();
        // In browsers, we don't have this information. This will do the right thing
        // in the ActiveRelayActor, though.
        #[cfg(wasm_browser)]
        let local_ips = Vec::new();
        let send_futs = self.active_relays.values().map(|handle| {
            let local_ips = local_ips.clone();
            async move {
                handle
                    .inbox_addr
                    .send(ActiveRelayMessage::CheckConnection { local_ips })
                    .await
                    .ok();
            }
        });
        n0_future::join_all(send_futs).await;
    }

    /// Cleans up [`ActiveRelayActor`]s which have stopped running.
    fn reap_active_relays(&mut self) {
        self.active_relays
            .retain(|_url, handle| !handle.inbox_addr.is_closed());

        // Make sure home relay exists
        if let Some(status) = self.config.my_relay.get() {
            self.active_relay_handle(status.url().clone());
        }
        self.log_active_relay();
    }

    /// Stops all [`ActiveRelayActor`]s and awaits for them to finish.
    async fn close_all_active_relays(&mut self) {
        self.cancel_token.cancel();
        let mut tasks = std::mem::take(&mut self.active_relay_tasks);
        // Drain instead of `join_all`, which panics on any `JoinError`.
        while let Some(res) = tasks.join_next().await {
            log_active_relay_task_result(res);
        }

        self.log_active_relay();
    }

    fn log_active_relay(&self) {
        debug!("{} active relay conns{}", self.active_relays.len(), {
            let mut s = String::new();
            if !self.active_relays.is_empty() {
                s += ":";
                for endpoint in self.active_relay_sorted() {
                    s += &format!(" relay-{endpoint}");
                }
            }
            s
        });
    }

    fn active_relay_sorted(&self) -> impl Iterator<Item = RelayUrl> + use<> {
        let mut ids: Vec<_> = self.active_relays.keys().cloned().collect();
        ids.sort();

        ids.into_iter()
    }
}

/// Reports how one [`ActiveRelayActor`] task ended, in the run loop and on shutdown.
fn log_active_relay_task_result(res: Result<(), JoinError>) {
    match res {
        Ok(()) => (),
        Err(err) if err.is_panic() => error!("ActiveRelayActor task panicked: {err:#?}"),
        Err(err) if err.is_cancelled() => error!("ActiveRelayActor cancelled: {err:#?}"),
        Err(err) => error!("ActiveRelayActor failed: {err:#?}"),
    }
}

/// Handle to one [`ActiveRelayActor`].
#[derive(Debug, Clone)]
struct ActiveRelayHandle {
    prio_inbox_addr: mpsc::Sender<ActiveRelayPrioMessage>,
    inbox_addr: mpsc::Sender<ActiveRelayMessage>,
    datagrams_send_queue: mpsc::Sender<RelaySendItem>,
    unavailable: watch::Receiver<bool>,
    stop_token: CancellationToken,
    auth_token: Option<RelayAuthToken>,
}

/// Exercise the real sender/actor boundary while one bounded relay egress is
/// deliberately not consumed. The other egress uses an ordinary relay client.
#[cfg(all(not(wasm_browser), feature = "miocube-test-hooks"))]
pub(super) async fn test_relay_send_isolation(
    healthy_url: RelayUrl,
    tls_config: rustls::ClientConfig,
) -> std::io::Result<()> {
    use std::{future::poll_fn, io, task::Poll};

    use super::RelaySender;
    use crate::socket::transports::Transmit;

    let echo_key = SecretKey::from_bytes(&[8; 32]);
    let peer = echo_key.public();
    let mut echo =
        relay::client::ClientBuilder::new(healthy_url.clone(), echo_key, DnsResolver::new())
            .tls_client_config(tls_config.clone())
            .connect()
            .await
            .map_err(io::Error::other)?;
    let _echo_task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        while let Some(message) = echo.next().await {
            let response = match message.map_err(io::Error::other)? {
                RelayToClientMsg::Datagrams {
                    remote_endpoint_id,
                    datagrams,
                } => ClientToRelayMsg::Datagrams {
                    dst_endpoint_id: remote_endpoint_id,
                    datagrams,
                },
                RelayToClientMsg::Ping(data) => ClientToRelayMsg::Pong(data),
                _ => continue,
            };
            echo.send(response).await.map_err(io::Error::other)?;
        }
        Ok::<_, io::Error>(())
    }));
    let config = Config {
        initial_home: None,
        resource_policy: Default::default(),
        my_relay: Default::default(),
        secret_key: SecretKey::from_bytes(&[1; 32]),
        dns_resolver: DnsResolver::new(),
        proxy_url: None,
        min_protocol_version: crate::RelayProtocolVersion::OLDEST,
        ipv6_reported: Arc::new(AtomicBool::new(false)),
        tls_config,
        metrics: Default::default(),
        relay_map: RelayMap::empty(),
    };
    let policy = config.resource_policy.clone();
    let cancel = CancellationToken::new();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let (received, mut responses) = mpsc::channel(16);
    let mut actor = RelayActor::new(config, received, cancel.clone());
    let stalled_url: RelayUrl = "https://stalled.invalid".parse().unwrap();
    let (stalled_queue, mut stalled_exit) = mpsc::channel(64);
    let (prio, _prio_rx) = mpsc::channel(32);
    let (inbox, _inbox_rx) = mpsc::channel(64);
    actor.active_relays.insert(
        stalled_url.clone(),
        ActiveRelayHandle {
            prio_inbox_addr: prio,
            inbox_addr: inbox,
            datagrams_send_queue: stalled_queue,
            unavailable: watch::channel(false).1,
            stop_token: CancellationToken::new(),
            auth_token: None,
        },
    );
    // Resolve B before the blocked A fixture, which intentionally has no
    // priority-message consumer, could participate in an unrelated route lookup.
    actor.active_relay_handle(healthy_url.clone()).unwrap();
    let (actor_tx, actor_rx) = mpsc::channel(256);
    let mut sender = RelaySender {
        actor: tokio_util::sync::PollSender::new(actor_tx),
        routes: BTreeMap::new(),
        resource_policy: policy,
    };
    let actor_task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(actor.run(actor_rx)));
    for index in 0u32..64 {
        let contents = index.to_be_bytes();
        let transmit = Transmit {
            ecn: None,
            contents: &contents,
            segment_size: None,
        };
        poll_fn(|cx| sender.poll_send(cx, stalled_url.clone(), peer, &transmit, None)).await?;
    }
    let pending = Transmit {
        ecn: None,
        contents: b"pending-A",
        segment_size: None,
    };
    let healthy = Transmit {
        ecn: None,
        contents: b"healthy-B",
        segment_size: None,
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        poll_fn(|cx| {
            // One endpoint driver uses the same cx/waker for both destinations.
            assert!(
                sender
                    .poll_send(cx, stalled_url.clone(), peer, &pending, None)
                    .is_pending()
            );
            match sender.poll_send(cx, healthy_url.clone(), peer, &healthy, None) {
                Poll::Ready(result) => Poll::Ready(result),
                Poll::Pending => Poll::Pending,
            }
        })
        .await?;
        let response = responses
            .recv()
            .await
            .ok_or_else(|| io::Error::other("relay receiver closed"))?;
        assert_eq!(response.url, healthy_url);
        assert_eq!(response.src, peer);
        assert_eq!(response.datagrams.contents.as_ref(), b"healthy-B");
        Ok::<_, io::Error>(())
    })
    .await
    .map_err(io::Error::other)??;
    assert_eq!(
        stalled_exit.len(),
        64,
        "A was not drained to let B progress"
    );
    for index in 0u32..64 {
        let item = stalled_exit.recv().await.unwrap();
        assert_eq!(
            item.frame.datagrams().contents.as_ref(),
            index.to_be_bytes()
        );
    }
    poll_fn(|cx| sender.poll_send(cx, stalled_url.clone(), peer, &pending, None)).await?;
    assert_eq!(
        stalled_exit
            .recv()
            .await
            .unwrap()
            .frame
            .datagrams()
            .contents
            .as_ref(),
        b"pending-A"
    );
    cancel.cancel();
    actor_task.await.map_err(io::Error::other)?;
    Ok(())
}

/// A single datagram received from a relay server.
///
/// This could be either a QUIC or DISCO packet.
#[derive(Debug)]
pub(crate) struct RelayRecvDatagram {
    pub(crate) url: RelayUrl,
    pub(crate) src: EndpointId,
    pub(crate) datagrams: Datagrams,
}

#[cfg(test)]
mod tests {
    #[tokio::test(start_paused = true)]
    async fn staged_packet_expires_across_backoff() {
        let (tx, mut rx) = mpsc::channel(1);
        let item = RelaySendItem::test(
            "https://relay.invalid".parse().unwrap(),
            SecretKey::from_bytes(&[2; 32]).public(),
            Datagrams::from(b"x"),
        );
        let mut head = None;
        tx.send(item).await.unwrap();
        ActiveRelayActor::next_pending(&mut rx, &mut head)
            .await
            .unwrap();
        tokio::time::advance(UNDELIVERABLE_DATAGRAM_TIMEOUT).await;
        assert!(!head.as_ref().unwrap().live());
        assert!(
            tokio::time::timeout(
                Duration::from_secs(1),
                ActiveRelayActor::next_pending(&mut rx, &mut head)
            )
            .await
            .is_err()
        );
        assert!(head.is_none());
    }

    #[tokio::test]
    async fn ready_read_and_write_follow_turn() {
        use super::{Direction, next_io};
        assert!(matches!(
            next_io(true, async {}, async {}).await,
            Direction::Read(())
        ));
        assert!(matches!(
            next_io(false, async {}, async {}).await,
            Direction::Write(())
        ));
    }

    #[test]
    fn immediate_pong_does_not_reset_retry() {
        assert!(!super::stable_session(true, Duration::from_millis(250)));
        assert!(!super::stable_session(false, super::PING_INTERVAL));
        assert!(super::stable_session(true, super::PING_INTERVAL));
    }

    #[test]
    fn relay_checks_liveness_when_interfaces_are_unknown() {
        let local = "192.0.2.1:1234".parse::<std::net::SocketAddr>().unwrap();
        let other = "192.0.2.2:1234".parse::<std::net::SocketAddr>().unwrap();
        assert!(super::check_relay_local_addr(&[], None).is_ok());
        assert!(super::check_relay_local_addr(&[], Some(local)).is_err());
        let known = [local.ip()];
        assert!(super::check_relay_local_addr(&known, Some(local)).is_ok());
        assert!(super::check_relay_local_addr(&known, Some(other)).is_err());
        assert!(super::check_relay_local_addr(&known, None).is_err());
    }

    use std::{
        sync::{Arc, atomic::AtomicBool},
        time::Duration,
    };

    use iroh_base::{EndpointId, RelayUrl, SecretKey};
    use iroh_relay::{
        PingTracker,
        protos::relay::Datagrams,
        tls::{CaTlsConfig, default_provider},
    };
    use n0_error::{AnyError as Error, Result, StackResultExt, StdResultExt};
    use n0_tracing_test::traced_test;
    use tokio::sync::{mpsc, oneshot};
    use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
    use tracing::{Instrument, info, info_span};

    use super::super::RelaySender;
    use super::{
        ActiveRelayActor, ActiveRelayActorOptions, ActiveRelayHandle, ActiveRelayMessage,
        ActiveRelayPrioMessage, Config, RELAY_INACTIVE_CLEANUP_TIME, RelayActor, RelayActorMessage,
        RelayConnectionOptions, RelayMap, RelayRecvDatagram, RelaySendItem, Report,
        UNDELIVERABLE_DATAGRAM_TIMEOUT,
    };
    use crate::socket::transports::Transmit;
    use crate::{dns::DnsResolver, metrics::SocketMetrics, test_utils};

    /// Abort stands in for the runtime drop that triggers this in the wild:
    /// `join_next` yields a cancelled `JoinError` either way.
    #[tokio::test]
    #[traced_test]
    async fn close_all_active_relays_survives_a_cancelled_task() {
        let (relay_datagram_recv_queue, _recv_rx) = mpsc::channel(1);
        let config = Config {
            initial_home: None,
            resource_policy: Default::default(),
            my_relay: Default::default(),
            secret_key: SecretKey::from_bytes(&[0u8; 32]),
            dns_resolver: DnsResolver::new(),
            proxy_url: None,
            min_protocol_version: crate::RelayProtocolVersion::OLDEST,
            ipv6_reported: Arc::new(AtomicBool::new(false)),
            tls_config: CaTlsConfig::insecure_skip_verify()
                .client_config(default_provider())
                .expect("infallible"),
            metrics: Default::default(),
            relay_map: RelayMap::empty(),
        };
        let mut actor =
            RelayActor::new(config, relay_datagram_recv_queue, CancellationToken::new());

        let handle = actor.active_relay_tasks.spawn(std::future::pending::<()>());
        handle.abort();

        // Panicked with `join_all`.
        actor.close_all_active_relays().await;

        assert!(actor.active_relay_tasks.is_empty());
        assert!(logs_contain("ActiveRelayActor cancelled"));
    }

    #[tokio::test]
    async fn no_preferred_relay_demotes_home_relay() {
        let (relay_datagram_recv_queue, _recv_rx) = mpsc::channel(1);
        let config = Config {
            initial_home: None,
            resource_policy: Default::default(),
            my_relay: Default::default(),
            secret_key: SecretKey::from_bytes(&[0u8; 32]),
            dns_resolver: DnsResolver::new(),
            proxy_url: None,
            ipv6_reported: Arc::new(AtomicBool::new(false)),
            tls_config: CaTlsConfig::insecure_skip_verify()
                .client_config(default_provider())
                .expect("infallible"),
            metrics: Default::default(),
            relay_map: RelayMap::empty(),
            min_protocol_version: crate::RelayProtocolVersion::OLDEST,
        };
        let mut actor =
            RelayActor::new(config, relay_datagram_recv_queue, CancellationToken::new());
        let url: RelayUrl = "https://relay.invalid".parse().unwrap();
        let (prio_inbox_addr, _prio_inbox_rx) = mpsc::channel(1);
        let (inbox_addr, mut inbox_rx) = mpsc::channel(1);
        let (datagrams_send_queue, _datagrams_send_rx) = mpsc::channel(1);
        let handle = ActiveRelayHandle {
            prio_inbox_addr,
            inbox_addr,
            datagrams_send_queue,
            unavailable: tokio::sync::watch::channel(false).1,
            auth_token: None,
            stop_token: CancellationToken::new(),
        };
        actor.active_relays.insert(url.clone(), handle);

        let report = Report {
            preferred_relay: Some(url),
            ..Default::default()
        };
        actor.on_network_change(report).await;
        let msg = inbox_rx.try_recv();
        assert!(
            matches!(msg, Ok(ActiveRelayMessage::SetHomeRelay(true))),
            "{msg:?}"
        );

        actor.on_network_change(Report::default()).await;
        assert_eq!(actor.config.my_relay.get(), None);
        let msg = inbox_rx.try_recv();
        assert!(
            matches!(msg, Ok(ActiveRelayMessage::SetHomeRelay(false))),
            "{msg:?}"
        );
    }

    /// Starts a new [`ActiveRelayActor`].
    #[allow(clippy::too_many_arguments)]
    fn start_active_relay_actor(
        secret_key: SecretKey,
        stop_token: CancellationToken,
        url: RelayUrl,
        prio_inbox_rx: mpsc::Receiver<ActiveRelayPrioMessage>,
        inbox_rx: mpsc::Receiver<ActiveRelayMessage>,
        relay_datagrams_send: mpsc::Receiver<RelaySendItem>,
        relay_datagrams_recv: mpsc::Sender<RelayRecvDatagram>,
        metrics: Arc<SocketMetrics>,
        span: tracing::Span,
    ) -> AbortOnDropHandle<()> {
        let opts = ActiveRelayActorOptions {
            url,
            prio_inbox_: prio_inbox_rx,
            inbox: inbox_rx,
            relay_datagrams_send,
            relay_datagrams_recv,
            connection_opts: RelayConnectionOptions {
                secret_key,
                dns_resolver: DnsResolver::new(),
                proxy_url: None,
                min_protocol_version: crate::RelayProtocolVersion::OLDEST,
                prefer_ipv6: Arc::new(AtomicBool::new(true)),
                tls_config: CaTlsConfig::insecure_skip_verify()
                    .client_config(default_provider())
                    .expect("infallible"),
                auth_token: None,
            },
            stop_token,
            metrics,
            my_relay: Default::default(),
            unavailable: tokio::sync::watch::channel(false).0,
        };
        let task = tokio::spawn(ActiveRelayActor::new(opts).run().instrument(span));
        AbortOnDropHandle::new(task)
    }

    /// Starts an [`ActiveRelayActor`] as an "iroh echo endpoint".
    ///
    /// This actor will connect to the relay server, pretending to be an iroh endpoint, and echo
    /// back any datagram it receives from the relay.  This is used by the
    /// [`ActiveRelayActor`] under test to check connectivity works.
    fn start_echo_endpoint(relay_url: RelayUrl) -> (EndpointId, AbortOnDropHandle<()>) {
        let secret_key = SecretKey::from_bytes(&[8u8; 32]);
        let (recv_datagram_tx, mut recv_datagram_rx) = mpsc::channel(16);
        let (send_datagram_tx, send_datagram_rx) = mpsc::channel(16);
        let (prio_inbox_tx, prio_inbox_rx) = mpsc::channel(8);
        let (inbox_tx, inbox_rx) = mpsc::channel(16);
        let cancel_token = CancellationToken::new();
        let actor_task = start_active_relay_actor(
            secret_key.clone(),
            cancel_token.clone(),
            relay_url.clone(),
            prio_inbox_rx,
            inbox_rx,
            send_datagram_rx,
            recv_datagram_tx,
            Default::default(),
            info_span!("echo-endpoint"),
        );
        let echo_task = tokio::spawn({
            async move {
                loop {
                    let datagram = recv_datagram_rx.recv().await;
                    if let Some(recv) = datagram {
                        let RelayRecvDatagram {
                            url,
                            src,
                            datagrams,
                        } = recv;
                        info!(from = %src.fmt_short(), "Received datagram");
                        let send = RelaySendItem::test(url, src, datagrams);
                        send_datagram_tx.send(send).await.ok();
                    }
                }
            }
            .instrument(info_span!("echo-task"))
        });
        let echo_task = AbortOnDropHandle::new(echo_task);
        let supervisor_task = tokio::spawn(async move {
            let _guard = cancel_token.drop_guard();
            // move the inboxes here so it is not dropped, as this stops the actor.
            let _prio_inbox_tx = prio_inbox_tx;
            let _inbox_tx = inbox_tx;
            tokio::select! {
                biased;
                _ = actor_task => (),
                _ = echo_task => (),
            };
        });
        let supervisor_task = AbortOnDropHandle::new(supervisor_task);
        (secret_key.public(), supervisor_task)
    }

    /// Sends a message to the echo endpoint, receives the response.
    ///
    /// This takes care of retry and timeout.  Because we don't know when both the
    /// endpoint-under-test and the echo endpoint will be ready and datagrams aren't queued to send
    /// forever, we have to retry a few times.
    async fn send_recv_echo(
        item: RelaySendItem,
        tx: &mpsc::Sender<RelaySendItem>,
        rx: &mut mpsc::Receiver<RelayRecvDatagram>,
    ) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(10), async move {
            loop {
                let res = tokio::time::timeout(UNDELIVERABLE_DATAGRAM_TIMEOUT, async {
                    let mut retry = item.clone();
                    retry.queued_at = super::Instant::now();
                    tx.send(retry).await.std_context("send item")?;
                    let RelayRecvDatagram {
                        url: _,
                        src: _,
                        datagrams,
                    } = rx.recv().await.unwrap();

                    assert_eq!(datagrams, *item.frame.datagrams());

                    Ok::<_, Error>(())
                })
                .await;
                if res.is_ok() {
                    break;
                }
            }
        })
        .await
        .expect("overall timeout exceeded");
        Ok(())
    }

    async fn send_routed(sender: &mut RelaySender, item: &RelaySendItem) -> std::io::Result<()> {
        let transmit = Transmit {
            ecn: None,
            contents: &item.frame.datagrams().contents,
            segment_size: item
                .frame
                .datagrams()
                .segment_size
                .map(|size| usize::from(size.get())),
        };
        std::future::poll_fn(|cx| {
            sender.poll_send(
                cx,
                item.url.clone(),
                item.remote_endpoint,
                &transmit,
                item.exact.clone(),
            )
        })
        .await
    }

    async fn send_recv_echo_routed(
        item: RelaySendItem,
        sender: &mut RelaySender,
        rx: &mut mpsc::Receiver<RelayRecvDatagram>,
    ) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let result = tokio::time::timeout(UNDELIVERABLE_DATAGRAM_TIMEOUT, async {
                    send_routed(sender, &item).await.std_context("send item")?;
                    let datagram = rx.recv().await.unwrap();
                    assert_eq!(datagram.datagrams, *item.frame.datagrams());
                    Ok::<_, Error>(())
                })
                .await;
                if let Ok(result) = result {
                    return result;
                }
            }
        })
        .await
        .expect("overall timeout exceeded")
    }

    /// Starts a [`RelayActor`] and returns its inbox, sender, receive queue and task.
    fn setup_relay_actor(
        metrics: Arc<SocketMetrics>,
    ) -> (
        mpsc::Sender<RelayActorMessage>,
        RelaySender,
        mpsc::Receiver<RelayRecvDatagram>,
        AbortOnDropHandle<()>,
    ) {
        let (datagram_recv_tx, datagram_recv_rx) = mpsc::channel(16);
        let config = Config {
            initial_home: None,
            resource_policy: Default::default(),
            my_relay: Default::default(),
            secret_key: SecretKey::from_bytes(&[1u8; 32]),
            dns_resolver: DnsResolver::new(),
            proxy_url: None,
            min_protocol_version: crate::RelayProtocolVersion::OLDEST,
            ipv6_reported: Arc::new(AtomicBool::new(false)),
            tls_config: CaTlsConfig::insecure_skip_verify()
                .client_config(default_provider())
                .expect("infallible"),
            metrics,
            relay_map: RelayMap::empty(),
        };
        let policy = config.resource_policy.clone();
        let actor = RelayActor::new(config, datagram_recv_tx, CancellationToken::new());
        let (msg_tx, msg_rx) = mpsc::channel(128);
        let sender = RelaySender {
            actor: tokio_util::sync::PollSender::new(msg_tx.clone()),
            routes: Default::default(),
            resource_policy: policy,
        };
        let task = AbortOnDropHandle::new(tokio::spawn(actor.run(msg_rx)));
        (msg_tx, sender, datagram_recv_rx, task)
    }

    #[tokio::test]
    #[traced_test]
    async fn test_active_relay_reconnect() -> Result {
        let (_relay_map, relay_url, _server) = test_utils::run_relay_server().await?;
        let (peer_endpoint, _echo_endpoint_task) = start_echo_endpoint(relay_url.clone());

        let secret_key = SecretKey::from_bytes(&[1u8; 32]);
        let (datagram_recv_tx, mut datagram_recv_rx) = mpsc::channel(16);
        let (send_datagram_tx, send_datagram_rx) = mpsc::channel(16);
        let (_prio_inbox_tx, prio_inbox_rx) = mpsc::channel(8);
        let (inbox_tx, inbox_rx) = mpsc::channel(16);
        let cancel_token = CancellationToken::new();
        let metrics = Arc::new(SocketMetrics::default());
        let task = start_active_relay_actor(
            secret_key,
            cancel_token.clone(),
            relay_url.clone(),
            prio_inbox_rx,
            inbox_rx,
            send_datagram_rx,
            datagram_recv_tx.clone(),
            metrics.clone(),
            info_span!("actor-under-test"),
        );

        // Send a datagram to our echo endpoint.
        info!("first echo");
        let hello_send_item =
            RelaySendItem::test(relay_url.clone(), peer_endpoint, Datagrams::from(b"hello"));
        send_recv_echo(
            hello_send_item.clone(),
            &send_datagram_tx,
            &mut datagram_recv_rx,
        )
        .await?;

        // Now ask to check the connection, triggering a ping but no reconnect.
        let (tx, rx) = oneshot::channel();
        inbox_tx
            .send(ActiveRelayMessage::GetLocalAddr(tx))
            .await
            .std_context("send get local addr msg")?;

        let local_addr = rx
            .await
            .std_context("wait for local addr msg")?
            .context("no local addr")?;
        info!(?local_addr, "check connection with addr");
        inbox_tx
            .send(ActiveRelayMessage::CheckConnection {
                local_ips: vec![local_addr.ip()],
            })
            .await
            .std_context("send check connection message")?;

        // Sync the ActiveRelayActor. Ping blocks it and we want to be sure it has handled
        // another inbox message before continuing.
        let (tx, rx) = oneshot::channel();
        inbox_tx
            .send(ActiveRelayMessage::GetLocalAddr(tx))
            .await
            .std_context("send get local addr msg")?;
        rx.await.std_context("recv send local addr msg")?;

        // Echo should still work.
        info!("second echo");
        send_recv_echo(
            hello_send_item.clone(),
            &send_datagram_tx,
            &mut datagram_recv_rx,
        )
        .await?;

        // Now ask to check the connection, this will reconnect without pinging because we
        // do not supply any "valid" local IP addresses.
        info!("check connection");
        inbox_tx
            .send(ActiveRelayMessage::CheckConnection {
                local_ips: Vec::new(),
            })
            .await
            .std_context("send check connection msg")?;

        // Give some time to reconnect, mostly to sort logs rather than functional.
        tokio::time::sleep(Duration::from_millis(10)).await;

        // Echo should still work.
        info!("third echo");
        send_recv_echo(
            hello_send_item.clone(),
            &send_datagram_tx,
            &mut datagram_recv_rx,
        )
        .await?;

        // Shut down the actor.
        cancel_token.cancel();
        task.await.std_context("wait for task to finish")?;

        // The actor connected once at startup and once more after the connection check
        // failed.
        assert_eq!(metrics.relay_conns_success.get(), 2);
        assert_eq!(
            metrics.relay_conns_closed.get(),
            2,
            "the connections are counted as closed once the actor stops"
        );

        Ok(())
    }

    #[tokio::test]
    #[traced_test]
    async fn test_active_relay_inactive() -> Result {
        let (_relay_map, relay_url, _server) = test_utils::run_relay_server().await?;

        let secret_key = SecretKey::from_bytes(&[1u8; 32]);
        let (datagram_recv_tx, _datagram_recv_rx) = mpsc::channel(16);
        let (_send_datagram_tx, send_datagram_rx) = mpsc::channel(16);
        let (_prio_inbox_tx, prio_inbox_rx) = mpsc::channel(8);
        let (inbox_tx, inbox_rx) = mpsc::channel(16);
        let cancel_token = CancellationToken::new();
        let metrics = Arc::new(SocketMetrics::default());
        let mut task = start_active_relay_actor(
            secret_key,
            cancel_token.clone(),
            relay_url,
            prio_inbox_rx,
            inbox_rx,
            send_datagram_rx,
            datagram_recv_tx,
            metrics.clone(),
            info_span!("actor-under-test"),
        );

        // Wait until the actor is connected to the relay server.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (tx, rx) = oneshot::channel();
                inbox_tx.send(ActiveRelayMessage::PingServer(tx)).await.ok();
                if tokio::time::timeout(Duration::from_millis(200), rx)
                    .await
                    .map(|resp| resp.is_ok())
                    .unwrap_or_default()
                {
                    break;
                }
            }
        })
        .await
        .std_context("timeout")?;

        assert_eq!(metrics.relay_conns_success.get(), 1);
        assert_eq!(
            metrics.relay_conns_closed.get(),
            0,
            "the connection is only counted as closed once it is gone"
        );

        // We now have an idling ActiveRelayActor.  If we advance time just a little it
        // should stay alive.
        info!("Stepping time forwards by RELAY_INACTIVE_CLEANUP_TIME / 2");
        tokio::time::pause();
        tokio::time::advance(RELAY_INACTIVE_CLEANUP_TIME / 2).await;
        tokio::time::resume();

        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut task)
                .await
                .is_err(),
            "actor task terminated"
        );

        // If we advance time a lot it should finish.
        info!("Stepping time forwards by RELAY_INACTIVE_CLEANUP_TIME");
        tokio::time::pause();
        tokio::time::advance(RELAY_INACTIVE_CLEANUP_TIME).await;
        tokio::time::resume();

        // We resume time for these timeouts, as there's actual I/O happening,
        // for example closing the TCP stream, so we actually need the tokio
        // runtime to idle a bit while the kernel is doing its thing.
        assert!(
            tokio::time::timeout(Duration::from_secs(1), task)
                .await
                .is_ok(),
            "actor task still running"
        );

        // The actor may have reconnected while we advanced time, because a ping to the relay
        // server can time out while time is frozen, so we do not assert an exact count here.
        assert_eq!(
            metrics.relay_conns_closed.get(),
            metrics.relay_conns_success.get(),
            "all connections are counted as closed once the actor stops"
        );

        cancel_token.cancel();
        Ok(())
    }

    #[tokio::test]
    #[traced_test]
    async fn undialable_relay_does_not_stall_relay_actor_on_network_changes() -> Result {
        let (_relay_map, relay_url, _server) = test_utils::run_relay_server().await?;
        let (peer_endpoint, _echo_endpoint_task) = start_echo_endpoint(relay_url.clone());
        let (msg_tx, mut sender, mut datagram_recv_rx, _task) =
            setup_relay_actor(Default::default());
        let undialable = RelaySendItem::test(
            "x://h/".parse().unwrap(),
            SecretKey::from_bytes(&[2u8; 32]).public(),
            Datagrams::from(b"lost"),
        );
        send_routed(&mut sender, &undialable)
            .await
            .std_context("relay actor alive")?;
        let hello = RelaySendItem::test(relay_url, peer_endpoint, Datagrams::from(b"hello"));
        send_recv_echo_routed(hello.clone(), &mut sender, &mut datagram_recv_rx).await?;

        for _ in 0..100 {
            assert!(
                msg_tx
                    .send(RelayActorMessage::CheckConnectionAfterNetworkChange)
                    .await
                    .is_ok(),
                "relay actor alive"
            );
        }

        send_recv_echo_routed(hello, &mut sender, &mut datagram_recv_rx).await
    }

    #[tokio::test(start_paused = true)]
    #[traced_test]
    async fn undialable_relay_actor_exits_when_inactive() -> Result {
        let (datagram_recv_tx, _datagram_recv_rx) = mpsc::channel(16);
        let (_send_datagram_tx, send_datagram_rx) = mpsc::channel(16);
        let (_prio_inbox_tx, prio_inbox_rx) = mpsc::channel(8);
        let (_inbox_tx, inbox_rx) = mpsc::channel(16);
        let task = start_active_relay_actor(
            SecretKey::from_bytes(&[1u8; 32]),
            CancellationToken::new(),
            "x://h/".parse().unwrap(),
            prio_inbox_rx,
            inbox_rx,
            send_datagram_rx,
            datagram_recv_tx,
            Default::default(),
            info_span!("actor-under-test"),
        );
        tokio::time::timeout(RELAY_INACTIVE_CLEANUP_TIME * 2, task)
            .await
            .std_context("actor task still running")?
            .std_context("actor task failed")?;
        Ok(())
    }

    #[tokio::test]
    #[traced_test]
    async fn active_relay_answers_routes_and_exits_when_server_ignores_close() -> Result {
        let (_relay_map, _relay_url, server) = test_utils::run_relay_server().await?;
        let server_addr = server.https_addr().context("no https addr")?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let proxy_url: RelayUrl = format!("https://{}", listener.local_addr()?)
            .parse()
            .unwrap();
        let (freeze_tx, freeze_rx) = oneshot::channel::<()>();
        let proxy = tokio::spawn(async move {
            let (mut client, _) = listener.accept().await?;
            let mut server = tokio::net::TcpStream::connect(server_addr).await?;
            tokio::select! {
                _ = tokio::io::copy_bidirectional(&mut client, &mut server) => {}
                _ = freeze_rx => {}
            }
            Ok::<_, std::io::Error>((client, server))
        });

        let (datagram_recv_tx, _datagram_recv_rx) = mpsc::channel(16);
        let (_send_datagram_tx, send_datagram_rx) = mpsc::channel(16);
        let (prio_inbox_tx, prio_inbox_rx) = mpsc::channel(8);
        let (inbox_tx, inbox_rx) = mpsc::channel(16);
        let stop = CancellationToken::new();
        let task = start_active_relay_actor(
            SecretKey::from_bytes(&[1u8; 32]),
            stop.clone(),
            proxy_url,
            prio_inbox_rx,
            inbox_rx,
            send_datagram_rx,
            datagram_recv_tx,
            Default::default(),
            info_span!("actor-under-test"),
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (tx, rx) = oneshot::channel();
                inbox_tx.send(ActiveRelayMessage::PingServer(tx)).await.ok();
                if tokio::time::timeout(Duration::from_millis(200), rx)
                    .await
                    .map(|resp| resp.is_ok())
                    .unwrap_or_default()
                {
                    break;
                }
            }
        })
        .await
        .std_context("timeout")?;

        freeze_tx.send(()).ok();
        let _frozen_streams = proxy
            .await
            .std_context("proxy task failed")?
            .std_context("proxy io failed")?;
        stop.cancel();

        let (tx, rx) = oneshot::channel();
        let peer = SecretKey::from_bytes(&[2u8; 32]).public();
        prio_inbox_tx
            .send(ActiveRelayPrioMessage::HasEndpointRoute(peer, tx))
            .await
            .std_context("actor gone")?;
        let has_route = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .std_context("no route reply while closing")?
            .std_context("route query dropped")?;
        assert!(!has_route);

        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .std_context("actor task still running")?
            .std_context("actor task failed")?;
        Ok(())
    }

    #[tokio::test]
    #[traced_test]
    async fn undialable_relay_does_not_block_datagrams_to_other_relays() -> Result {
        let (_relay_map, relay_url, _server) = test_utils::run_relay_server().await?;
        let (peer_endpoint, _echo_endpoint_task) = start_echo_endpoint(relay_url.clone());
        let metrics = Arc::new(SocketMetrics::default());
        let (_msg_tx, mut sender, mut datagram_recv_rx, _task) = setup_relay_actor(metrics.clone());
        let hello = RelaySendItem::test(relay_url, peer_endpoint, Datagrams::from(b"hello"));
        send_recv_echo_routed(hello.clone(), &mut sender, &mut datagram_recv_rx).await?;

        let undialable = RelaySendItem::test(
            "foo://x/".parse().unwrap(),
            SecretKey::from_bytes(&[2u8; 32]).public(),
            Datagrams::from(b"lost"),
        );
        send_routed(&mut sender, &undialable)
            .await
            .std_context("relay actor alive")?;
        let transmit = Transmit {
            ecn: None,
            contents: &undialable.frame.datagrams().contents,
            segment_size: None,
        };
        let saturated = std::future::poll_fn(|cx| {
            for _ in 0..100 {
                match sender.poll_send(
                    cx,
                    undialable.url.clone(),
                    undialable.remote_endpoint,
                    &transmit,
                    None,
                ) {
                    std::task::Poll::Ready(Ok(())) => {}
                    std::task::Poll::Ready(Err(error)) => {
                        return std::task::Poll::Ready(Err(error));
                    }
                    std::task::Poll::Pending => return std::task::Poll::Ready(Ok(true)),
                }
            }
            std::task::Poll::Ready(Ok(false))
        })
        .await
        .std_context("relay actor alive")?;
        assert!(
            saturated,
            "undialable relay's bounded queue must apply backpressure"
        );

        tokio::time::timeout(
            UNDELIVERABLE_DATAGRAM_TIMEOUT,
            send_recv_echo_routed(hello, &mut sender, &mut datagram_recv_rx),
        )
        .await
        .std_context("datagrams to the working relay stalled")??;
        Ok(())
    }

    #[tokio::test]
    async fn test_ping_tracker() {
        tokio::time::pause();
        let mut tracker = PingTracker::default();

        let ping0 = tracker.new_ping();

        let res = tokio::time::timeout(Duration::from_secs(1), tracker.timeout()).await;
        assert!(res.is_err(), "no ping timeout has elapsed yet");

        tracker.pong_received(ping0);
        let res = tokio::time::timeout(Duration::from_secs(10), tracker.timeout()).await;
        assert!(res.is_err(), "ping completed before timeout");

        let _ping1 = tracker.new_ping();

        let res = tokio::time::timeout(Duration::from_secs(10), tracker.timeout()).await;
        assert!(res.is_ok(), "ping timeout should have happened");

        let _ping2 = tracker.new_ping();

        tokio::time::sleep(Duration::from_secs(10)).await;
        let res = tokio::time::timeout(Duration::from_millis(1), tracker.timeout()).await;
        assert!(res.is_ok(), "ping timeout happened in the past");

        let res = tokio::time::timeout(Duration::from_secs(10), tracker.timeout()).await;
        assert!(res.is_err(), "ping timeout should only happen once");
    }

    #[tokio::test]
    #[traced_test]
    async fn test_prio_inbox_answered_during_backoff() {
        tokio::time::pause();
        let secret_key = SecretKey::from_bytes(&[1u8; 32]);
        let peer = SecretKey::from_bytes(&[2u8; 32]).public();
        let url: RelayUrl = "https://relay.invalid".parse().unwrap();
        let (prio_inbox_tx, prio_inbox_rx) = mpsc::channel(8);
        let (_inbox_tx, inbox_rx) = mpsc::channel(16);
        let (_send_datagram_tx, send_datagram_rx) = mpsc::channel(16);
        let (recv_datagram_tx, _recv_datagram_rx) = mpsc::channel(16);
        let opts = ActiveRelayActorOptions {
            url,
            prio_inbox_: prio_inbox_rx,
            inbox: inbox_rx,
            relay_datagrams_send: send_datagram_rx,
            relay_datagrams_recv: recv_datagram_tx,
            connection_opts: RelayConnectionOptions {
                secret_key,
                dns_resolver: DnsResolver::new(),
                proxy_url: None,
                min_protocol_version: crate::RelayProtocolVersion::OLDEST,
                prefer_ipv6: Arc::new(AtomicBool::new(true)),
                tls_config: CaTlsConfig::insecure_skip_verify()
                    .client_config(default_provider())
                    .expect("infallible"),
                auth_token: None,
            },
            stop_token: CancellationToken::new(),
            metrics: Default::default(),
            my_relay: Default::default(),
            unavailable: tokio::sync::watch::channel(false).0,
        };
        let mut actor = ActiveRelayActor::new(opts);

        let backoff = tokio::spawn(async move {
            let keep_running = actor.sleep_backoff(Some(Duration::from_secs(10))).await;
            (actor, keep_running)
        });

        // Query the actor while it waits out the backoff delay. The reply must
        // arrive well before the delay elapses; before the backoff wait
        // serviced the priority inbox, this reply only arrived after the
        // remaining backoff delay (up to one ping interval).
        let (tx, rx) = oneshot::channel();
        prio_inbox_tx
            .send(ActiveRelayPrioMessage::HasEndpointRoute(peer, tx))
            .await
            .expect("actor alive");
        let reply = tokio::time::timeout(Duration::from_secs(1), rx)
            .await
            .expect("no reply within 1s of a 10s backoff")
            .expect("sender dropped");
        assert!(!reply, "a disconnected relay has no endpoint routes");

        // The backoff itself still runs to completion.
        let (mut actor, keep_running) = backoff.await.expect("backoff task panicked");
        assert_eq!(
            keep_running,
            super::BackoffWake::Retry,
            "backoff should complete normally"
        );
        _inbox_tx
            .send(ActiveRelayMessage::CheckConnection {
                local_ips: Vec::new(),
            })
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(1),
                actor.sleep_backoff(Some(Duration::from_secs(10)))
            )
            .await
            .unwrap(),
            super::BackoffWake::Retry
        );
    }

    #[test]
    fn test_home_relay_watch_url_guard() {
        use super::{HomeRelayWatch, RelayConnectionState};
        use crate::endpoint::RelayStatus;

        let watch = HomeRelayWatch::default();
        let a: RelayUrl = "https://a.example.com".parse().unwrap();
        let b: RelayUrl = "https://b.example.com".parse().unwrap();

        // Actor A becomes home and connects
        watch.set(a.clone(), RelayConnectionState::Connecting);
        watch.set_status(&a, RelayConnectionState::Connected);
        assert_eq!(
            watch.get(),
            Some(RelayStatus::new(a.clone(), RelayConnectionState::Connected)),
        );

        // RelayActor migrates home to B
        watch.set(b.clone(), RelayConnectionState::Connecting);

        // Old actor A tries to write -- rejected because URL changed
        watch.set_status(
            &a,
            RelayConnectionState::Disconnected { last_failure: None },
        );
        assert_eq!(
            watch.get(),
            Some(RelayStatus::new(
                b.clone(),
                RelayConnectionState::Connecting
            )),
        );

        // Actor B writes normally
        watch.set_status(&b, RelayConnectionState::Connected);
        assert_eq!(
            watch.get(),
            Some(RelayStatus::new(b, RelayConnectionState::Connected)),
        );
    }

    #[tokio::test]
    async fn resolve_send_route_does_not_substitute_other_active_relay_for_multipath_url() {
        super::verify_relay_send_route_does_not_substitute_other_active_relay().await;
    }

    #[tokio::test]
    async fn signaling_priority_cooldown_prevents_flapping_and_protects_connected_home() {
        use std::collections::BTreeMap;

        use n0_future::time::Instant;

        use crate::socket::transports::RelayConnectionState;

        let custom_high: RelayUrl = "https://custom-high.example.com".parse().unwrap();
        let official_low: RelayUrl = "https://official-low.example.com".parse().unwrap();
        let relay_map = RelayMap::from_iter([custom_high.clone(), official_low.clone()]);
        let ch = custom_high.clone();
        let ol = official_low.clone();
        let policy = crate::endpoint::RelayResourcePolicy::new(|_, _| true).with_signaling_priority(
            move |url| {
                if url == &ch {
                    Some(0)
                } else if url == &ol {
                    Some(1)
                } else {
                    None
                }
            },
        );
        let (relay_datagram_recv_queue, _recv_rx) = mpsc::channel(4);
        let config = Config {
            initial_home: Some(custom_high.clone()),
            resource_policy: policy,
            my_relay: Default::default(),
            secret_key: SecretKey::from_bytes(&[7u8; 32]),
            dns_resolver: DnsResolver::new(),
            proxy_url: None,
            ipv6_reported: Arc::new(AtomicBool::new(false)),
            tls_config: CaTlsConfig::insecure_skip_verify()
                .client_config(default_provider())
                .expect("infallible"),
            metrics: Default::default(),
            relay_map,
            min_protocol_version: crate::RelayProtocolVersion::OLDEST,
        };
        let mut actor =
            RelayActor::new(config, relay_datagram_recv_queue, CancellationToken::new());

        // Pre-populate both active relay handles so set_home_relay delivers SetHomeRelay
        // without trying to open real network connections.
        let mut rxs = BTreeMap::new();
        for url in [custom_high.clone(), official_low.clone()] {
            let (prio_inbox_addr, _prio_rx) = mpsc::channel(4);
            let (inbox_addr, inbox_rx) = mpsc::channel(4);
            let (datagrams_send_queue, _dg_rx) = mpsc::channel(4);
            actor.active_relays.insert(
                url.clone(),
                ActiveRelayHandle {
                    prio_inbox_addr,
                    inbox_addr,
                    datagrams_send_queue,
                    unavailable: tokio::sync::watch::channel(false).1,
                    auth_token: None,
                    stop_token: CancellationToken::new(),
                },
            );
            rxs.insert(url, inbox_rx);
        }

        // 0. While custom_high is still Connecting (e.g. WS handshake over a CF Tunnel),
        // an early QAD report containing only official_low must NOT preempt custom_high.
        actor
            .config
            .my_relay
            .set(custom_high.clone(), RelayConnectionState::Connecting);
        let report_only_low = Report {
            preferred_relay: Some(official_low.clone()),
            ..Default::default()
        };
        actor.on_network_change(report_only_low.clone()).await;
        assert_eq!(
            actor.config.my_relay.get().map(|s| s.url().clone()),
            Some(custom_high.clone()),
            "early lower-priority report must not preempt higher-priority Connecting home"
        );

        // 1. Connected higher-priority home must NOT be demoted by a report containing only official_low.
        actor
            .config
            .my_relay
            .set(custom_high.clone(), RelayConnectionState::Connected);
        actor.on_network_change(report_only_low.clone()).await;
        assert_eq!(
            actor.config.my_relay.get().map(|s| s.url().clone()),
            Some(custom_high.clone())
        );

        // 1b. Disconnected higher-priority home yields immediately to a lower-priority report candidate.
        actor.config.my_relay.set(
            custom_high.clone(),
            RelayConnectionState::Disconnected { last_failure: None },
        );
        actor.on_network_change(report_only_low).await;
        assert_eq!(
            actor.config.my_relay.get().map(|s| s.url().clone()),
            Some(official_low.clone()),
            "disconnected higher-priority home must fail over to available lower-priority candidate"
        );
        // Drain SetHomeRelay notifications generated by the failover above.
        while rxs.get_mut(&custom_high).unwrap().try_recv().is_ok() {}
        while rxs.get_mut(&official_low).unwrap().try_recv().is_ok() {}

        // 2. When custom_high is in 30s failover cooldown and we failed over to official_low,
        // a report recommending custom_high must NOT flap back until cooldown expires.
        actor.failed_homes.insert(custom_high.clone(), Instant::now());
        actor
            .config
            .my_relay
            .set(official_low.clone(), RelayConnectionState::Connected);
        let mut report_both = Report {
            preferred_relay: Some(custom_high.clone()),
            ..Default::default()
        };
        report_both.relay_latency.update_relay(
            custom_high.clone(),
            Duration::from_millis(10),
            crate::net_report::Probe::Https,
        );
        report_both.relay_latency.update_relay(
            official_low.clone(),
            Duration::from_millis(40),
            crate::net_report::Probe::Https,
        );
        actor.on_network_change(report_both.clone()).await;
        assert_eq!(
            actor.config.my_relay.get().map(|s| s.url().clone()),
            Some(official_low.clone())
        );

        // 3. Once cooldown is cleared (e.g., config/token hot-reload or 30s expiry),
        // custom_high promotes immediately.
        actor.failed_homes.remove(&custom_high);
        actor.on_network_change(report_both).await;
        let promoted = rxs.get_mut(&custom_high).unwrap().try_recv();
        assert!(
            matches!(promoted, Ok(ActiveRelayMessage::SetHomeRelay(true))),
            "expected promotion to custom_high, got {promoted:?}"
        );
    }

    #[tokio::test]
    async fn home_relay_signaling_disabled_suppresses_home_residency_and_allows_toggle_and_data_relay()
    {
        let relay_a: RelayUrl = "https://relay-a.example.com".parse().unwrap();
        let relay_b: RelayUrl = "https://relay-b.example.com".parse().unwrap();
        let peer = SecretKey::from_bytes(&[11u8; 32]).public();
        let secret_key = SecretKey::from_bytes(&[12u8; 32]);
        let relay_map = RelayMap::from_iter([relay_a.clone(), relay_b.clone()]);
        let my_relay = super::HomeRelayWatch::default();
        my_relay.set_signaling_enabled(false);

        let config = Config {
            initial_home: Some(relay_a.clone()),
            resource_policy: crate::endpoint::RelayResourcePolicy::default(),
            my_relay: my_relay.clone(),
            secret_key,
            dns_resolver: DnsResolver::new(),
            proxy_url: None,
            min_protocol_version: crate::RelayProtocolVersion::OLDEST,
            ipv6_reported: Arc::new(AtomicBool::new(false)),
            tls_config: CaTlsConfig::insecure_skip_verify()
                .client_config(default_provider())
                .expect("infallible"),
            metrics: Default::default(),
            relay_map,
        };
        let (recv_tx, _recv_rx) = mpsc::channel(4);
        let cancel_token = CancellationToken::new();
        let mut actor = RelayActor::new(config, recv_tx, cancel_token.clone());

        // Pre-populate handles so we can assert SetHomeRelay notifications without dialing.
        let (inbox_a_tx, mut inbox_a_rx) = mpsc::channel(8);
        let (prio_a_tx, _prio_a_rx) = mpsc::channel(4);
        let (dg_a_tx, _dg_a_rx) = mpsc::channel(4);
        let (_unavail_a_tx, unavail_a_rx) = tokio::sync::watch::channel(false);
        actor.active_relays.insert(
            relay_a.clone(),
            ActiveRelayHandle {
                inbox_addr: inbox_a_tx,
                prio_inbox_addr: prio_a_tx,
                datagrams_send_queue: dg_a_tx,
                unavailable: unavail_a_rx,
                stop_token: CancellationToken::new(),
                auth_token: None,
            },
        );
        let (inbox_b_tx, _inbox_b_rx) = mpsc::channel(8);
        let (prio_b_tx, _prio_b_rx) = mpsc::channel(4);
        let (dg_b_tx, _dg_b_rx) = mpsc::channel(4);
        let (_unavail_b_tx, unavail_b_rx) = tokio::sync::watch::channel(false);
        actor.active_relays.insert(
            relay_b.clone(),
            ActiveRelayHandle {
                inbox_addr: inbox_b_tx,
                prio_inbox_addr: prio_b_tx,
                datagrams_send_queue: dg_b_tx,
                unavailable: unavail_b_rx,
                stop_token: CancellationToken::new(),
                auth_token: None,
            },
        );

        // 1. Network change report while signaling is disabled must leave my_relay == None.
        let mut report = Report::default();
        report.preferred_relay = Some(relay_a.clone());
        actor.on_network_change(report).await;
        assert!(
            my_relay.get().is_none(),
            "home relay must stay None when home_relay_signaling_enabled is false"
        );
        assert!(
            inbox_a_rx.try_recv().is_err(),
            "must not send SetHomeRelay(true) while home relay signaling is disabled"
        );

        // 2. On-demand DataRelay route resolution still succeeds while signaling is disabled.
        let route = actor
            .resolve_send_route(relay_b.clone(), peer, None)
            .await
            .expect("on-demand DataRelay must remain usable when Home Relay signaling is off");
        assert_eq!(route.url, relay_b);

        // 3. Run the actor loop: startup must NOT dial initial_home while disabled.
        let (msg_tx, msg_rx) = mpsc::channel(8);
        let task = tokio::spawn(actor.run(msg_rx));
        tokio::task::yield_now().await;
        assert!(
            my_relay.get().is_none(),
            "startup must suppress initial_home when signaling is disabled"
        );

        // 4. Toggling signaling back to `true` immediately resumes Home Relay selection.
        my_relay.set_signaling_enabled(true);
        let enabled_msg = tokio::time::timeout(Duration::from_secs(2), inbox_a_rx.recv())
            .await
            .expect("expected SetHomeRelay(true) after re-enabling signaling");
        assert!(
            matches!(enabled_msg, Some(ActiveRelayMessage::SetHomeRelay(true))),
            "expected SetHomeRelay(true) on relay_a, got {enabled_msg:?}"
        );
        assert_eq!(
            my_relay.get().as_ref().map(|s| s.url().clone()),
            Some(relay_a.clone())
        );

        // 5. Toggling signaling back to `false` clears my_relay and demotes the home handle.
        my_relay.set_signaling_enabled(false);
        let demoted_msg = tokio::time::timeout(Duration::from_secs(2), inbox_a_rx.recv())
            .await
            .expect("expected SetHomeRelay(false) after disabling signaling");
        assert!(
            matches!(demoted_msg, Some(ActiveRelayMessage::SetHomeRelay(false))),
            "expected SetHomeRelay(false) on relay_a, got {demoted_msg:?}"
        );
        assert!(
            my_relay.get().is_none(),
            "my_relay must clear immediately when signaling is toggled off"
        );

        drop(msg_tx);
        cancel_token.cancel();
        let _ = task.await;
    }
}

#[cfg(all(not(wasm_browser), any(test, feature = "miocube-test-hooks")))]
#[doc(hidden)]
pub async fn verify_relay_send_route_does_not_substitute_other_active_relay() {
    let relay_a: RelayUrl = "https://relay-a.example.com".parse().unwrap();
    let relay_b: RelayUrl = "https://relay-b.example.com".parse().unwrap();
    let peer = SecretKey::generate().public();
    let secret_key = SecretKey::generate();
    let relay_map = RelayMap::from_iter([relay_a.clone(), relay_b.clone()]);
    let config = Config {
        initial_home: Some(relay_a.clone()),
        resource_policy: crate::endpoint::RelayResourcePolicy::default(),
        my_relay: HomeRelayWatch::default(),
        secret_key,
        dns_resolver: DnsResolver::new(),
        proxy_url: None,
        min_protocol_version: crate::RelayProtocolVersion::OLDEST,
        ipv6_reported: Arc::new(AtomicBool::new(false)),
        tls_config: crate::tls::CaTlsConfig::default()
            .client_config(crate::tls::default_provider())
            .expect("infallible"),
        metrics: Default::default(),
        relay_map,
    };
    let (recv_tx, _recv_rx) = mpsc::channel(4);
    let cancel_token = CancellationToken::new();
    let mut actor = RelayActor::new(config, recv_tx, cancel_token.clone());

    // Simulate an existing active relay_a that already knows `peer` (HasEndpointRoute -> true).
    let (inbox_tx, _inbox_rx) = mpsc::channel(4);
    let (prio_tx, mut prio_rx) = mpsc::channel(4);
    let (dg_tx, mut _dg_rx) = mpsc::channel(4);
    let (_unavail_tx, unavail_rx) = watch::channel(false);
    actor.active_relays.insert(
        relay_a.clone(),
        ActiveRelayHandle {
            inbox_addr: inbox_tx,
            prio_inbox_addr: prio_tx,
            datagrams_send_queue: dg_tx,
            unavailable: unavail_rx,
            stop_token: CancellationToken::new(),
            auth_token: None,
        },
    );
    let responder = tokio::spawn(async move {
        while let Some(msg) = prio_rx.recv().await {
            let ActiveRelayPrioMessage::HasEndpointRoute(_, tx) = msg;
            let _ = tx.send(true);
        }
    });

    let route = actor
        .resolve_send_route(relay_b.clone(), peer, None)
        .await
        .unwrap();
    assert_eq!(
        route.url, relay_b,
        "multipath send must not substitute another relay"
    );
    assert!(
        _dg_rx.try_recv().is_err(),
        "relay_a must not receive relay_b's packet"
    );
    cancel_token.cancel();
    responder.abort();
    while actor.active_relay_tasks.join_next().await.is_some() {}
}

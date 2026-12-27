//! Native async IRC signaling client (`irc://`, `ircs://`, `ws://`, `wss://`),
//! encrypted contact signaling session, and bounded iroh custom transport.
//!
//! Uses MioCube's zero-dependency [`miocube_core::irc_datagram`] wire codec with
//! BLAKE3-keyed blinded channels and `XChaCha20Poly1305` encrypted contact payloads.

use std::{
    collections::VecDeque,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use bytes::BytesMut;
use futures_channel::mpsc;
use futures_util::{SinkExt, StreamExt};
use iroh::endpoint::transports::{CustomEndpoint, CustomSender, CustomTransport, RecvInfo, Transmit};
use iroh_base::CustomAddr;
use n0_watcher::{Direct, Watchable};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::watch,
};
use tokio_websockets::{ClientBuilder, Limits, Message, WebSocketStream};

use miocube_core::mqtt_datagram::SideChannelKey;
use miocube_types::host_ipc::LocalApiSecret;

pub use miocube_core::irc_datagram::{
    self as wire, AssemblySnapshot, EncryptedContactReassembly, IRC_LINE_LIMIT, IrcFacility,
    MAX_DATAGRAM, Profile, QUEUE_DEPTH, Qualification, Reassembly, Route, Service, TRANSPORT_ID,
    address_for, blinded_channel, blinded_nick, route_from_addr,
};

use crate::{
    mqtt_discovery::ContactPayload,
    mqtt_transport::{PlainOrTlsStream, connect_plain_or_tls},
};

const WS_IRC_SUBPROTOCOL: &str = "text.ircv3.net";
const MAX_IRC_READ_BUF: usize = 16 * 1024;
const MAX_CONTACT_PLAINTEXT: usize = 1536;

enum IrcIo {
    Stream(PlainOrTlsStream),
    WebSocket(Box<WebSocketStream<PlainOrTlsStream>>),
}

/// Cancel-safe line-oriented IRC connection over TCP, TLS, WS, or WSS.
pub struct IrcConnection {
    io: IrcIo,
    read_buf: BytesMut,
    pending_lines: VecDeque<String>,
}

impl std::fmt::Debug for IrcConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IrcConnection")
            .field("buffered_bytes", &self.read_buf.len())
            .finish_non_exhaustive()
    }
}

impl IrcConnection {
    /// Connect to an IRC server URL (`irc://`, `ircs://`, `ws://`, or `wss://`).
    pub async fn connect(
        raw_url: &str,
        connect_timeout: Duration,
        tls_config: Option<Arc<rustls::ClientConfig>>,
    ) -> io::Result<Self> {
        let parsed = url::Url::parse(raw_url)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, format!("invalid IRC URL: {err}")))?;
        let host = parsed
            .host_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "IRC URL missing host"))?
            .to_owned();
        let scheme = parsed.scheme();
        let io = match scheme {
            "irc" => {
                let port = parsed.port().unwrap_or(6667);
                IrcIo::Stream(
                    connect_plain_or_tls(&host, port, false, connect_timeout, tls_config).await?,
                )
            }
            "ircs" => {
                let port = parsed.port().unwrap_or(6697);
                IrcIo::Stream(
                    connect_plain_or_tls(&host, port, true, connect_timeout, tls_config).await?,
                )
            }
            "ws" | "wss" => {
                let use_tls = scheme == "wss";
                let port = parsed.port().unwrap_or(if use_tls { 443 } else { 80 });
                let underlying =
                    connect_plain_or_tls(&host, port, use_tls, connect_timeout, tls_config).await?;
                let builder = ClientBuilder::new()
                    .uri(parsed.as_str())
                    .map_err(io::Error::other)?
                    .add_header(
                        "sec-websocket-protocol".parse().map_err(io::Error::other)?,
                        WS_IRC_SUBPROTOCOL.parse().map_err(io::Error::other)?,
                    )
                    .map_err(io::Error::other)?
                    .limits(Limits::default().max_payload_len(Some(MAX_IRC_READ_BUF)));
                let (ws, _response) =
                    tokio::time::timeout(connect_timeout, builder.connect_on(underlying))
                        .await
                        .map_err(|_| {
                            io::Error::new(io::ErrorKind::TimedOut, "IRC WebSocket upgrade timed out")
                        })?
                        .map_err(io::Error::other)?;
                IrcIo::WebSocket(Box::new(ws))
            }
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unsupported IRC URL scheme: {other}"),
                ));
            }
        };
        Ok(Self {
            io,
            read_buf: BytesMut::with_capacity(4096),
            pending_lines: VecDeque::new(),
        })
    }

    /// Write one pre-formatted IRC line (must end in `\r\n` and fit 512 bytes).
    pub async fn send_line(&mut self, line: &str) -> io::Result<()> {
        if line.len() > IRC_LINE_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "IRC outbound line exceeds 512 bytes",
            ));
        }
        match &mut self.io {
            IrcIo::Stream(stream) => {
                stream.write_all(line.as_bytes()).await?;
                stream.flush().await
            }
            IrcIo::WebSocket(ws) => {
                let trimmed = line.trim_end_matches(['\r', '\n']);
                ws.send(Message::text(trimmed.to_owned()))
                    .await
                    .map_err(io::Error::other)
            }
        }
    }

    /// Cancel-safe read of the next IRC protocol line (without trailing CR/LF).
    pub async fn recv_line(&mut self) -> io::Result<String> {
        loop {
            if let Some(line) = self.pending_lines.pop_front() {
                return Ok(line);
            }
            if let Some(newline_pos) = self.read_buf.iter().position(|&b| b == b'\n') {
                let raw = self.read_buf.split_to(newline_pos + 1);
                let mut slice = &raw[..];
                while let Some(&last) = slice.last() {
                    if last == b'\n' || last == b'\r' {
                        slice = &slice[..slice.len() - 1];
                    } else {
                        break;
                    }
                }
                if slice.is_empty() {
                    continue;
                }
                let text = String::from_utf8_lossy(slice).into_owned();
                return Ok(text);
            }
            if self.read_buf.len() > MAX_IRC_READ_BUF {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "IRC line exceeded maximum buffer limit",
                ));
            }
            match &mut self.io {
                IrcIo::Stream(stream) => {
                    let read = stream.read_buf(&mut self.read_buf).await?;
                    if read == 0 {
                        if !self.read_buf.is_empty() {
                            let rem = self.read_buf.split();
                            let text = String::from_utf8_lossy(&rem)
                                .trim_end_matches(['\r', '\n'])
                                .to_owned();
                            if !text.is_empty() {
                                return Ok(text);
                            }
                        }
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "IRC server closed connection",
                        ));
                    }
                }
                IrcIo::WebSocket(ws) => {
                    let Some(frame) = ws.next().await else {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "IRC WebSocket closed",
                        ));
                    };
                    let msg = frame.map_err(io::Error::other)?;
                    if let Some(text) = msg.as_text() {
                        for part in text.split('\n') {
                            let clean = part.trim_end_matches('\r');
                            if !clean.is_empty() {
                                self.pending_lines.push_back(clean.to_owned());
                            }
                        }
                    } else if msg.is_binary() {
                        self.read_buf.extend_from_slice(msg.as_payload());
                    } else if msg.is_close() {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "IRC WebSocket received Close frame",
                        ));
                    } else if msg.is_ping() || msg.is_pong() {
                        continue;
                    }
                }
            }
        }
    }

    pub async fn shutdown(&mut self) -> io::Result<()> {
        match &mut self.io {
            IrcIo::Stream(stream) => stream.shutdown().await,
            IrcIo::WebSocket(ws) => ws.close().await.map_err(io::Error::other),
        }
    }
}

// ---------------------------------------------------------------------------
// Encrypted IRC contact signaling session
// ---------------------------------------------------------------------------

/// Configuration for connecting to a single IRC backup signaling server.
#[derive(Clone)]
pub struct IrcBrokerConfig {
    pub url: String,
    pub auth_token: Option<LocalApiSecret>,
    pub profile: Profile,
    pub keep_alive: Duration,
    pub connect_timeout: Duration,
    pub tls_config: Option<Arc<rustls::ClientConfig>>,
}

impl std::fmt::Debug for IrcBrokerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IrcBrokerConfig")
            .field("url", &self.url)
            .field("has_auth_token", &self.auth_token.is_some())
            .field("keep_alive", &self.keep_alive)
            .field("connect_timeout", &self.connect_timeout)
            .finish()
    }
}

impl IrcBrokerConfig {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            auth_token: None,
            profile: Profile::default(),
            keep_alive: Duration::from_secs(20),
            connect_timeout: Duration::from_secs(5),
            tls_config: None,
        }
    }
}

/// Decrypted contact payload received over an IRC side-channel session.
#[derive(Clone, Debug)]
pub struct ReceivedIrcContact {
    pub payload: ContactPayload,
    pub channel: String,
    pub received_at: Instant,
}

/// Live encrypted IRC contact session joined to a blinded channel.
pub struct IrcContactSession {
    conn: IrcConnection,
    key: SideChannelKey,
    nick: String,
    channel: String,
    profile: Profile,
    qualification: Qualification,
    reassembly: EncryptedContactReassembly,
    started: Instant,
    keep_alive: Duration,
    last_ping_sent: Instant,
    pending_ping_token: Option<String>,
}

impl IrcContactSession {
    /// Connect to `config.url`, register with an ephemeral blinded nick,
    /// `JOIN` the keyed blinded channel, and wait until `366` readiness.
    pub async fn connect(config: &IrcBrokerConfig, key: &SideChannelKey) -> io::Result<Self> {
        config.profile.validate()?;
        let mut conn =
            IrcConnection::connect(&config.url, config.connect_timeout, config.tls_config.clone())
                .await?;
        let nick = blinded_nick(rand::random());
        let channel = blinded_channel(key);

        if let Some(token) = &config.auth_token {
            let pass_line = wire::encode_pass(token.as_str())?;
            tokio::time::timeout(config.connect_timeout, conn.send_line(&pass_line))
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "IRC PASS write timed out"))??;
        }
        let nick_line = wire::encode_nick(&nick)?;
        let user_line = wire::encode_user(&nick, "miocube")?;
        tokio::time::timeout(config.connect_timeout, async {
            conn.send_line(&nick_line).await?;
            conn.send_line(&user_line).await
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "IRC registration write timed out"))??;

        let mut qualification = Qualification::default();
        let deadline = tokio::time::Instant::now() + config.connect_timeout;
        while !qualification.ready {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "IRC registration or JOIN timed out",
                ));
            }
            let raw_line = tokio::time::timeout(remaining, conn.recv_line())
                .await
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::TimedOut, "IRC registration or JOIN timed out")
                })??;
            let Ok(parsed) = wire::parse_line(&raw_line) else {
                continue;
            };
            let replies = qualification.receive(&parsed, &nick, &channel)?;
            for reply in replies {
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                tokio::time::timeout(rem, conn.send_line(&reply))
                    .await
                    .map_err(|_| {
                        io::Error::new(io::ErrorKind::TimedOut, "IRC handshake reply timed out")
                    })??;
            }
        }

        Ok(Self {
            conn,
            key: key.clone(),
            nick,
            channel,
            profile: config.profile.clone(),
            qualification,
            reassembly: EncryptedContactReassembly::new(config.profile.assembly_ttl_ms),
            started: Instant::now(),
            keep_alive: config.keep_alive.max(Duration::from_millis(200)),
            last_ping_sent: Instant::now(),
            pending_ping_token: None,
        })
    }

    pub fn channel(&self) -> &str {
        &self.channel
    }

    /// Encrypt, fragment, and transmit a [`ContactPayload`] onto the blinded IRC channel.
    pub async fn publish(&mut self, payload: &ContactPayload) -> io::Result<()> {
        payload.validate()?;
        let json = serde_json::to_vec(payload)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        if json.len() > MAX_CONTACT_PLAINTEXT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "IRC contact payload exceeds maximum encoded size",
            ));
        }
        let capacity = self.qualification.fragment_capacity(&self.channel)?;
        let fragments = wire::encode_encrypted_contact_fragments(
            &self.key,
            &self.channel,
            rand::random(),
            &json,
            capacity,
        )?;
        let pacing = Duration::from_millis(self.qualification.fragment_interval_ms(&self.profile));
        for (idx, body) in fragments.iter().enumerate() {
            if idx > 0 {
                tokio::time::sleep(pacing).await;
            }
            let line = self.qualification.privmsg_line(&self.channel, body)?;
            self.conn.send_line(&line).await?;
        }
        Ok(())
    }

    /// Cancel-safe receive of the next authenticated [`ContactPayload`] with IRC `PING`/`PONG` keepalive.
    pub async fn recv_next(&mut self) -> io::Result<ReceivedIrcContact> {
        loop {
            let next_ping_at = self.last_ping_sent + self.keep_alive;
            let wait = next_ping_at.saturating_duration_since(Instant::now());
            match tokio::time::timeout(wait, self.conn.recv_line()).await {
                Ok(Ok(raw_line)) => {
                    let Ok(parsed) = wire::parse_line(&raw_line) else {
                        continue;
                    };
                    if parsed.command == "PONG" {
                        self.pending_ping_token = None;
                        continue;
                    }
                    let replies =
                        self.qualification
                            .receive(&parsed, &self.nick, &self.channel)?;
                    for reply in replies {
                        self.conn.send_line(&reply).await?;
                    }
                    if parsed.command == "PRIVMSG"
                        && parsed
                            .args
                            .first()
                            .is_some_and(|ch| ch.eq_ignore_ascii_case(&self.channel))
                        && !parsed.prefix_nick().eq_ignore_ascii_case(&self.nick)
                    {
                        let now_ms = self.started.elapsed().as_millis() as u64;
                        if let Some(plain) = self.reassembly.receive(
                            &self.key,
                            &self.channel,
                            parsed.trailing,
                            now_ms,
                        ) && plain.len() <= MAX_CONTACT_PLAINTEXT
                            && let Ok(payload) = serde_json::from_slice::<ContactPayload>(&plain)
                            && payload.validate().is_ok()
                        {
                            return Ok(ReceivedIrcContact {
                                payload,
                                channel: self.channel.clone(),
                                received_at: Instant::now(),
                            });
                        }
                    }
                }
                Ok(Err(err)) => return Err(err),
                Err(_) => {
                    if self.pending_ping_token.is_some() {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "IRC keepalive PONG timed out",
                        ));
                    }
                    let token = format!("mc{}", hex::encode(rand::random::<[u8; 4]>()));
                    let ping = wire::encode_ping(&token)?;
                    self.conn.send_line(&ping).await?;
                    self.last_ping_sent = Instant::now();
                    self.pending_ping_token = Some(token);
                }
            }
        }
    }

    /// Gracefully `PART` the blinded channel and `QUIT` the IRC server.
    pub async fn close(&mut self) -> io::Result<()> {
        if let Ok(part) = wire::encode_part(&self.channel, "done") {
            let _ = self.conn.send_line(&part).await;
        }
        if let Ok(quit) = wire::encode_quit("done") {
            let _ = self.conn.send_line(&quit).await;
        }
        self.qualification.retire();
        self.conn.shutdown().await
    }
}

/// Initiator one-shot helper: connect to IRC server, join blinded channel,
/// publish one encrypted [`ContactPayload`], and quit cleanly.
pub async fn publish_irc_contact(
    config: &IrcBrokerConfig,
    key: &SideChannelKey,
    payload: &ContactPayload,
) -> io::Result<()> {
    let mut session = IrcContactSession::connect(config, key).await?;
    let res = tokio::time::timeout(config.connect_timeout, session.publish(payload))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "IRC contact publish timed out"))?;
    let _ = tokio::time::timeout(Duration::from_millis(500), session.close()).await;
    res
}

/// Initiator helper: connect to IRC server, publish an encrypted query on the
/// blinded channel, and wait for a matching encrypted `Reply`.
pub async fn publish_and_await_irc_reply(
    config: &IrcBrokerConfig,
    key: &SideChannelKey,
    query: &ContactPayload,
    reply_timeout: Duration,
) -> io::Result<ContactPayload> {
    let mut session = IrcContactSession::connect(config, key).await?;
    session.publish(query).await?;
    let deadline = tokio::time::Instant::now() + reply_timeout;
    let result = loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out awaiting encrypted IRC contact reply",
            ));
        }
        match tokio::time::timeout(remaining, session.recv_next()).await {
            Ok(Ok(received)) => {
                if received.payload.kind == crate::mqtt_discovery::ContactMessageKind::Reply
                    && received.payload.nonce == query.nonce
                    && received.payload.sender != query.sender
                    && query
                        .target
                        .is_none_or(|expected| received.payload.sender == expected)
                {
                    break Ok(received.payload);
                }
            }
            Ok(Err(err)) => break Err(err),
            Err(_) => {
                break Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out awaiting encrypted IRC contact reply",
                ));
            }
        }
    };
    let _ = tokio::time::timeout(Duration::from_millis(500), session.close()).await;
    result
}

// ---------------------------------------------------------------------------
// Bounded iroh CustomTransport / CustomEndpoint / CustomSender carrier (MIR2)
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct Traffic {
    pub sent: AtomicU64,
    pub fragments: AtomicU64,
    pub received: AtomicU64,
    pub rejected: AtomicU64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct IrcReport {
    pub qualification: Qualification,
    pub assembly: AssemblySnapshot,
    pub ready_ms: Option<u64>,
    pub part_sent: bool,
    pub quit_sent: bool,
    pub pong_sent: u64,
    pub received_bytes: u64,
}

struct Outbound {
    target: Route,
    bytes: Vec<u8>,
    queued: Instant,
}

struct Packet {
    source: Route,
    bytes: Vec<u8>,
}

#[derive(Debug)]
struct Shared {
    service: Service,
    route: Route,
    outbound: Mutex<mpsc::Sender<Outbound>>,
    traffic: Arc<Traffic>,
    report: Arc<Mutex<IrcReport>>,
    shutdown: watch::Sender<bool>,
}

impl Shared {
    fn poll_datagram(
        &self,
        cx: &mut Context<'_>,
        dst: &CustomAddr,
        bytes: &[u8],
    ) -> Poll<io::Result<()>> {
        if *self.shutdown.borrow() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "IRC carrier closed",
            )));
        }
        let target = match route_from_addr(dst, Some(self.service)) {
            Ok(target) => target,
            Err(err) => return Poll::Ready(Err(err)),
        };
        if bytes.is_empty() || bytes.len() > MAX_DATAGRAM {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid IRC datagram size",
            )));
        }
        let mut sender = self.outbound.lock().unwrap_or_else(|e| e.into_inner());
        match sender.poll_ready(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(_)) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "IRC carrier driver stopped",
            ))),
            Poll::Ready(Ok(())) => match sender.try_send(Outbound {
                target,
                bytes: bytes.to_vec(),
                queued: Instant::now(),
            }) {
                Ok(()) => Poll::Ready(Ok(())),
                Err(_) => {
                    self.traffic.rejected.fetch_add(1, Ordering::Relaxed);
                    Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "IRC outbound queue full",
                    )))
                }
            },
        }
    }
}

/// Native IRC custom signaling transport implementing iroh's [`CustomTransport`].
#[derive(Clone)]
pub struct IrcTransport {
    facility: IrcFacility,
    service: Service,
    route: Route,
    profile: Profile,
    auth_token: Option<zeroize::Zeroizing<String>>,
    tls_config: Option<Arc<rustls::ClientConfig>>,
    connect_timeout: Duration,
    traffic: Arc<Traffic>,
    report: Arc<Mutex<IrcReport>>,
    addresses: Watchable<Vec<CustomAddr>>,
    shutdown: watch::Sender<bool>,
}

impl std::fmt::Debug for IrcTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IrcTransport")
            .field("logical_id", &self.facility.logical_id)
            .field("native_url", &self.facility.native_url)
            .field("channel", &self.facility.channel)
            .finish_non_exhaustive()
    }
}

impl IrcTransport {
    pub fn new(facility: IrcFacility, service: Service, profile: Profile) -> io::Result<Self> {
        profile.validate()?;
        let (shutdown, _) = watch::channel(false);
        Ok(Self {
            facility,
            service,
            route: rand::random(),
            profile,
            auth_token: None,
            tls_config: None,
            connect_timeout: Duration::from_secs(7),
            traffic: Arc::new(Traffic::default()),
            report: Arc::new(Mutex::new(IrcReport::default())),
            addresses: Watchable::new(Vec::new()),
            shutdown,
        })
    }

    pub fn with_auth_token(mut self, token: Option<String>) -> Self {
        self.auth_token = token.map(zeroize::Zeroizing::new);
        self
    }

    pub fn with_tls_config(mut self, tls_config: Arc<rustls::ClientConfig>) -> Self {
        self.tls_config = Some(tls_config);
        self
    }

    pub fn route_address(&self) -> CustomAddr {
        address_for(Some(self.service), self.route)
    }

    pub fn traffic(&self) -> Arc<Traffic> {
        self.traffic.clone()
    }

    pub fn report(&self) -> IrcReport {
        self.report.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn close(&self) {
        let _ = self.shutdown.send(true);
        let _ = self.addresses.set(Vec::new());
    }

    pub fn bind_datagram(&self) -> io::Result<IrcDatagram> {
        Ok(IrcDatagram {
            endpoint: self.bind_endpoint()?,
        })
    }

    fn bind_endpoint(&self) -> io::Result<IrcEndpoint> {
        let (outbound_tx, outbound_rx) = mpsc::channel::<Outbound>(QUEUE_DEPTH);
        let (incoming_tx, incoming_rx) = tokio::sync::mpsc::channel::<Packet>(QUEUE_DEPTH);
        let shared = Arc::new(Shared {
            service: self.service,
            route: self.route,
            outbound: Mutex::new(outbound_tx),
            traffic: self.traffic.clone(),
            report: self.report.clone(),
            shutdown: self.shutdown.clone(),
        });
        let args = IrcDriverArgs {
            url: self.facility.native_url.clone(),
            channel: self.facility.channel.clone(),
            profile: self.profile.clone(),
            auth_token: self.auth_token.clone(),
            tls_config: self.tls_config.clone(),
            connect_timeout: self.connect_timeout,
            addresses: self.addresses.clone(),
            shared: shared.clone(),
        };
        let stop_rx = self.shutdown.subscribe();
        tokio::spawn(async move {
            let _ = run_irc_driver(args, outbound_rx, incoming_tx, stop_rx).await;
        });
        Ok(IrcEndpoint {
            shared,
            addresses: self.addresses.clone(),
            receiver: incoming_rx,
        })
    }
}

struct IrcDriverArgs {
    url: String,
    channel: String,
    profile: Profile,
    auth_token: Option<zeroize::Zeroizing<String>>,
    tls_config: Option<Arc<rustls::ClientConfig>>,
    connect_timeout: Duration,
    addresses: Watchable<Vec<CustomAddr>>,
    shared: Arc<Shared>,
}

async fn run_irc_driver(
    args: IrcDriverArgs,
    mut outbound: mpsc::Receiver<Outbound>,
    incoming: tokio::sync::mpsc::Sender<Packet>,
    mut stop: watch::Receiver<bool>,
) -> io::Result<()> {
    let started = Instant::now();
    let mut conn = IrcConnection::connect(&args.url, args.connect_timeout, args.tls_config).await?;
    let nick = blinded_nick(rand::random());
    if let Some(token) = &args.auth_token {
        let mut pass_line = zeroize::Zeroizing::new(wire::encode_pass(token)?);
        conn.send_line(&pass_line).await?;
        pass_line.clear();
    }
    conn.send_line(&wire::encode_nick(&nick)?).await?;
    conn.send_line(&wire::encode_user(&nick, "miocube")?).await?;

    let mut qualification = Qualification::default();
    let mut reassembly = Reassembly::new(args.profile.clone())?;
    let mut active_frags: VecDeque<String> = VecDeque::new();
    let mut next_send_at = tokio::time::Instant::now();
    let mut expiry_tick = tokio::time::interval(Duration::from_millis(100));

    loop {
        let interval = Duration::from_millis(qualification.fragment_interval_ms(&args.profile));
        tokio::select! {
            biased;
            _ = stop.changed() => {
                if *stop.borrow() {
                    let part_ok = if let Ok(part) = wire::encode_part(&args.channel, "closed") {
                        conn.send_line(&part).await.is_ok()
                    } else {
                        false
                    };
                    let quit_ok = if let Ok(quit) = wire::encode_quit("closed") {
                        conn.send_line(&quit).await.is_ok()
                    } else {
                        false
                    };
                    let _ = conn.shutdown().await;
                    qualification.retire();
                    let mut rep = args.shared.report.lock().unwrap_or_else(|e| e.into_inner());
                    rep.part_sent = part_ok;
                    rep.quit_sent = quit_ok;
                    rep.qualification = qualification;
                    let _ = args.addresses.set(Vec::new());
                    return Ok(());
                }
            }
            _ = expiry_tick.tick() => {
                let now_ms = started.elapsed().as_millis() as u64;
                reassembly.expire(now_ms);
                args.shared.report.lock().unwrap_or_else(|e| e.into_inner()).assembly = reassembly.snapshot();
                if !qualification.ready && started.elapsed() > args.connect_timeout {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "IRC registration or JOIN deadline"));
                }
            }
            _ = tokio::time::sleep_until(next_send_at), if qualification.ready && !active_frags.is_empty() => {
                if let Some(part) = active_frags.pop_front() {
                    let line = qualification.privmsg_line(&args.channel, &part)?;
                    conn.send_line(&line).await?;
                    args.shared.traffic.fragments.fetch_add(1, Ordering::Relaxed);
                    next_send_at = tokio::time::Instant::now() + interval;
                    if active_frags.is_empty() {
                        args.shared.traffic.sent.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            item = outbound.next(), if qualification.ready && active_frags.is_empty() => {
                let Some(item) = item else { return Ok(()); };
                if item.queued.elapsed().as_millis() as u64 > args.profile.queue_ttl_ms {
                    args.shared.traffic.rejected.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let cap = qualification.fragment_capacity(&args.channel)?;
                let parts = wire::fragments_with_capacity(
                    item.target,
                    args.shared.route,
                    rand::random(),
                    &item.bytes,
                    cap,
                )?;
                active_frags = parts.into();
            }
            line_res = conn.recv_line() => {
                let raw_line = line_res?;
                let Ok(parsed) = wire::parse_line(&raw_line) else {
                    continue;
                };
                let was_ready = qualification.ready;
                let replies = qualification.receive(&parsed, &nick, &args.channel)?;
                for reply in replies {
                    if reply.starts_with("PONG ") {
                        args.shared.report.lock().unwrap_or_else(|e| e.into_inner()).pong_sent += 1;
                    }
                    conn.send_line(&reply).await?;
                }
                let now_ms = started.elapsed().as_millis() as u64;
                if !was_ready && qualification.ready {
                    let _ = args.addresses.set(vec![address_for(Some(args.shared.service), args.shared.route)]);
                    let mut rep = args.shared.report.lock().unwrap_or_else(|e| e.into_inner());
                    rep.ready_ms = Some(now_ms);
                }
                if qualification.ready
                    && parsed.command == "PRIVMSG"
                    && parsed.args.first().is_some_and(|ch| ch.eq_ignore_ascii_case(&args.channel))
                    && let Some((source, bytes)) = reassembly.receive(parsed.trailing, args.shared.route, now_ms)
                {
                    let len = bytes.len() as u64;
                    if incoming.try_send(Packet { source, bytes }).is_ok() {
                        args.shared.traffic.received.fetch_add(1, Ordering::Relaxed);
                        args.shared.report.lock().unwrap_or_else(|e| e.into_inner()).received_bytes += len;
                    } else {
                        args.shared.traffic.rejected.fetch_add(1, Ordering::Relaxed);
                    }
                }
                let mut rep = args.shared.report.lock().unwrap_or_else(|e| e.into_inner());
                rep.qualification = qualification.clone();
                rep.assembly = reassembly.snapshot();
            }
        }
    }
}

impl CustomTransport for IrcTransport {
    fn resource(&self) -> Option<(iroh::RelayUrl, iroh::endpoint::RelayResourceUse)> {
        self.facility
            .wss_url
            .parse()
            .ok()
            .map(|url| (url, iroh::endpoint::RelayResourceUse::Signaling))
    }

    fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
        Ok(Box::new(self.bind_endpoint()?))
    }
}

#[derive(Debug)]
struct IrcEndpoint {
    shared: Arc<Shared>,
    addresses: Watchable<Vec<CustomAddr>>,
    receiver: tokio::sync::mpsc::Receiver<Packet>,
}

impl Drop for IrcEndpoint {
    fn drop(&mut self) {
        let _ = self.shared.shutdown.send(true);
    }
}

/// Direct datagram handle for tests and standalone IRC signaling consumers.
pub struct IrcDatagram {
    endpoint: IrcEndpoint,
}

impl IrcDatagram {
    pub fn local_addresses(&self) -> Vec<CustomAddr> {
        self.endpoint.addresses.get()
    }

    pub async fn send(&self, target: &CustomAddr, bytes: &[u8]) -> io::Result<()> {
        futures_util::future::poll_fn(|cx| self.endpoint.shared.poll_datagram(cx, target, bytes))
            .await
    }

    pub async fn receive(&mut self) -> io::Result<(CustomAddr, Vec<u8>)> {
        let pkt = self
            .endpoint
            .receiver
            .recv()
            .await
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "IRC carrier closed"))?;
        Ok((
            address_for(Some(self.endpoint.shared.service), pkt.source),
            pkt.bytes,
        ))
    }
}

impl CustomEndpoint for IrcEndpoint {
    fn watch_local_addrs(&self) -> Direct<Vec<CustomAddr>> {
        self.addresses.watch()
    }

    fn create_sender(&self) -> Arc<dyn CustomSender> {
        Arc::new(IrcSender(self.shared.clone()))
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        infos: &mut [RecvInfo],
    ) -> Poll<io::Result<usize>> {
        if bufs.is_empty() {
            return Poll::Ready(Ok(0));
        }
        loop {
            let packet = match self.receiver.poll_recv(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(packet)) => packet,
                Poll::Ready(None) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "IRC carrier closed",
                    )));
                }
            };
            if packet.bytes.len() > bufs[0].len() {
                continue;
            }
            bufs[0][..packet.bytes.len()].copy_from_slice(&packet.bytes);
            metas[0] = noq_udp::RecvMeta::default();
            metas[0].len = packet.bytes.len();
            metas[0].stride = packet.bytes.len();
            infos[0] = RecvInfo::new(
                address_for(Some(self.shared.service), packet.source),
                Some(address_for(Some(self.shared.service), self.shared.route)),
            );
            return Poll::Ready(Ok(1));
        }
    }
}

#[derive(Debug)]
struct IrcSender(Arc<Shared>);

impl CustomSender for IrcSender {
    fn is_valid_send_addr(&self, addr: &CustomAddr) -> bool {
        route_from_addr(addr, Some(self.0.service)).is_ok()
    }

    fn can_bootstrap_connection(&self, addr: &CustomAddr) -> bool {
        self.is_valid_send_addr(addr)
            && self.0.report.lock().unwrap_or_else(|e| e.into_inner()).qualification.ready
            && !*self.0.shutdown.borrow()
    }

    fn poll_send(
        &self,
        cx: &mut Context,
        dst: &CustomAddr,
        _src: Option<&CustomAddr>,
        transmit: &Transmit<'_>,
    ) -> Poll<io::Result<()>> {
        self.0.poll_datagram(cx, dst, transmit.contents)
    }
}

//! Native async MQTT 3.1.1 stream driver and bounded iroh custom transport.
//!
//! Supports `mqtt://` (TCP), `mqtts://` (TLS via `tokio-rustls`), and
//! `ws://` / `wss://` (WebSocket binary framing via `tokio-websockets` with the
//! `mqtt` subprotocol) using MioCube's zero-dependency [`miocube_core::mqtt_datagram`]
//! wire codec.

use std::{
    io,
    pin::Pin,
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
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::TcpStream,
    sync::watch,
};
use tokio_rustls::TlsConnector;
use tokio_websockets::{ClientBuilder, Limits, Message, WebSocketStream};

pub use miocube_core::mqtt_datagram::{
    self as wire, MAX_DATAGRAM, MAX_MQTT_PACKET, MqttConnectParams, MqttFacility, MqttPacket,
    QUEUE_DEPTH, Qualification, Route, Service, SideChannelKey, TRANSPORT_ID, address_for,
    blinded_route_topic, route_from_addr,
};

const WS_MQTT_SUBPROTOCOL: &str = "mqtt";
const MAX_CONNECT_FRAME_STEPS: usize = 32;

/// Build MioCube's default TLS 1.3 client configuration with `webpki-roots`.
pub(crate) fn default_tls_config() -> io::Result<Arc<rustls::ClientConfig>> {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config =
        rustls::ClientConfig::builder_with_provider(crate::endpoint_crypto::tls256_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(io::Error::other)?
            .with_root_certificates(roots)
            .with_no_client_auth();
    Ok(Arc::new(config))
}

pub(crate) enum PlainOrTlsStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for PlainOrTlsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for PlainOrTlsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
        }
    }
}

pub(crate) async fn connect_plain_or_tls(
    host: &str,
    port: u16,
    use_tls: bool,
    connect_timeout: Duration,
    tls_config: Option<Arc<rustls::ClientConfig>>,
) -> io::Result<PlainOrTlsStream> {
    let tcp = tokio::time::timeout(connect_timeout, TcpStream::connect((host, port)))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TCP connect timed out"))??;
    let _ = tcp.set_nodelay(true);
    if !use_tls {
        return Ok(PlainOrTlsStream::Plain(tcp));
    }
    let tls = match tls_config {
        Some(cfg) => cfg,
        None => default_tls_config()?,
    };
    let server_name = rustls::pki_types::ServerName::try_from(host.to_owned())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid TLS server name"))?;
    let connector = TlsConnector::from(tls);
    let tls_stream = tokio::time::timeout(connect_timeout, connector.connect(server_name, tcp))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TLS handshake timed out"))??;
    Ok(PlainOrTlsStream::Tls(Box::new(tls_stream)))
}

enum MqttIo {
    Stream(PlainOrTlsStream),
    WebSocket(Box<WebSocketStream<PlainOrTlsStream>>),
}

/// Active MQTT 3.1.1 client connection over TCP, TLS, WS, or WSS.
pub struct MqttConnection {
    io: MqttIo,
    read_buf: BytesMut,
    next_packet_id: u16,
}

impl std::fmt::Debug for MqttConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MqttConnection")
            .field("buffered_bytes", &self.read_buf.len())
            .finish_non_exhaustive()
    }
}

impl MqttConnection {
    /// Connect to an MQTT broker URL (`mqtt://`, `mqtts://`, `ws://`, or `wss://`),
    /// send `CONNECT`, and verify `CONNACK(0)`.
    pub async fn connect(
        raw_url: &str,
        params: &MqttConnectParams,
        connect_timeout: Duration,
        tls_config: Option<Arc<rustls::ClientConfig>>,
    ) -> io::Result<Self> {
        let parsed = url::Url::parse(raw_url)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, format!("invalid MQTT URL: {err}")))?;
        let host = parsed
            .host_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "MQTT URL missing host"))?
            .to_owned();
        let scheme = parsed.scheme();
        let io = match scheme {
            "mqtt" => {
                let port = parsed.port().unwrap_or(1883);
                MqttIo::Stream(
                    connect_plain_or_tls(&host, port, false, connect_timeout, tls_config).await?,
                )
            }
            "mqtts" => {
                let port = parsed.port().unwrap_or(8883);
                MqttIo::Stream(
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
                        WS_MQTT_SUBPROTOCOL.parse().map_err(io::Error::other)?,
                    )
                    .map_err(io::Error::other)?
                    .limits(Limits::default().max_payload_len(Some(MAX_MQTT_PACKET * 2)));
                let (ws, _response) =
                    tokio::time::timeout(connect_timeout, builder.connect_on(underlying))
                        .await
                        .map_err(|_| {
                            io::Error::new(io::ErrorKind::TimedOut, "MQTT WebSocket upgrade timed out")
                        })?
                        .map_err(io::Error::other)?;
                MqttIo::WebSocket(Box::new(ws))
            }
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unsupported MQTT URL scheme: {other}"),
                ));
            }
        };

        let mut conn = Self {
            io,
            read_buf: BytesMut::with_capacity(4096),
            next_packet_id: 1,
        };
        let connect_bytes = wire::encode_connect(params)?;
        tokio::time::timeout(connect_timeout, conn.write_raw(&connect_bytes))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "MQTT CONNECT write timed out"))??;

        let packet = tokio::time::timeout(connect_timeout, conn.recv_packet())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "MQTT CONNACK timed out"))??;
        match packet {
            MqttPacket::ConnAck { return_code: 0, .. } => Ok(conn),
            MqttPacket::ConnAck { return_code, .. } => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("MQTT broker rejected CONNECT with code {return_code}"),
            )),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected MQTT CONNACK after CONNECT",
            )),
        }
    }

    fn alloc_packet_id(&mut self) -> u16 {
        let id = self.next_packet_id;
        self.next_packet_id = self.next_packet_id.wrapping_add(1).max(1);
        id
    }

    async fn write_raw(&mut self, bytes: &[u8]) -> io::Result<()> {
        match &mut self.io {
            MqttIo::Stream(stream) => {
                stream.write_all(bytes).await?;
                stream.flush().await
            }
            MqttIo::WebSocket(ws) => ws
                .send(Message::binary(bytes.to_vec()))
                .await
                .map_err(io::Error::other),
        }
    }

    /// Subscribe to a topic (QoS 0) and wait for a matching `SUBACK`.
    /// Any `PUBLISH` packets arriving before `SUBACK` are returned in `Vec<MqttPacket>`.
    pub async fn subscribe(
        &mut self,
        topic: &str,
        timeout: Duration,
    ) -> io::Result<Vec<MqttPacket>> {
        let packet_id = self.alloc_packet_id();
        let wire_bytes = wire::encode_subscribe(packet_id, topic)?;
        tokio::time::timeout(timeout, self.write_raw(&wire_bytes))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "MQTT SUBSCRIBE write timed out"))??;

        let mut early_publishes = Vec::new();
        let deadline = tokio::time::Instant::now() + timeout;
        for _ in 0..MAX_CONNECT_FRAME_STEPS {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "MQTT SUBACK timed out",
                ));
            }
            let packet = tokio::time::timeout(remaining, self.recv_packet())
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "MQTT SUBACK timed out"))??;
            match packet {
                MqttPacket::SubAck {
                    packet_id: ack_id,
                    return_codes,
                } if ack_id == packet_id => {
                    let code = return_codes.first().copied().unwrap_or(0x80);
                    if code == 0x80 || code > 2 {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!("MQTT SUBSCRIBE rejected: {code:#x}"),
                        ));
                    }
                    return Ok(early_publishes);
                }
                MqttPacket::PingResp => {}
                publish @ MqttPacket::Publish { .. } => early_publishes.push(publish),
                _ => {}
            }
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "MQTT SUBACK not received within frame budget",
        ))
    }

    /// Unsubscribe from a topic (best-effort).
    pub async fn unsubscribe(&mut self, topic: &str) -> io::Result<()> {
        let packet_id = self.alloc_packet_id();
        let wire_bytes = wire::encode_unsubscribe(packet_id, topic)?;
        self.write_raw(&wire_bytes).await
    }

    /// Publish a QoS 0 payload to `topic`.
    pub async fn publish(&mut self, topic: &str, payload: &[u8]) -> io::Result<()> {
        let wire_bytes = wire::encode_publish(topic, payload)?;
        self.write_raw(&wire_bytes).await
    }

    /// Send an MQTT `PINGREQ` keepalive.
    pub async fn ping(&mut self) -> io::Result<()> {
        self.write_raw(&wire::encode_pingreq()).await
    }

    /// Send `DISCONNECT` and close the underlying transport cleanly.
    pub async fn disconnect(&mut self) -> io::Result<()> {
        let _ = self.write_raw(&wire::encode_disconnect()).await;
        match &mut self.io {
            MqttIo::Stream(stream) => stream.shutdown().await,
            MqttIo::WebSocket(ws) => ws.close().await.map_err(io::Error::other),
        }
    }

    /// Read the next complete MQTT 3.1.1 packet from the broker.
    pub async fn recv_packet(&mut self) -> io::Result<MqttPacket> {
        loop {
            if let Some((packet, consumed)) = wire::decode_packet(&self.read_buf)? {
                let _ = self.read_buf.split_to(consumed);
                return Ok(packet);
            }
            if self.read_buf.len() > MAX_MQTT_PACKET * 2 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MQTT read buffer exceeded maximum frame limit",
                ));
            }
            match &mut self.io {
                MqttIo::Stream(stream) => {
                    let read = stream.read_buf(&mut self.read_buf).await?;
                    if read == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "MQTT broker closed connection",
                        ));
                    }
                }
                MqttIo::WebSocket(ws) => {
                    let Some(frame) = ws.next().await else {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "MQTT WebSocket stream closed",
                        ));
                    };
                    let msg = frame.map_err(io::Error::other)?;
                    if msg.is_binary() {
                        self.read_buf.extend_from_slice(msg.as_payload());
                    } else if msg.is_close() {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "MQTT WebSocket received Close frame",
                        ));
                    } else if msg.is_ping() || msg.is_pong() {
                        // tokio_websockets responds to control pings internally.
                        continue;
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Bounded iroh CustomTransport / CustomEndpoint / CustomSender carrier
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct Traffic {
    pub sent: AtomicU64,
    pub sent_bytes: AtomicU64,
    pub received: AtomicU64,
    pub received_bytes: AtomicU64,
    pub rejected: AtomicU64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MqttReport {
    pub qualification: Qualification,
    pub ready_ms: Option<u64>,
    pub unsubscribe_sent: bool,
    pub disconnect_sent: bool,
}

struct Outbound {
    target: Route,
    bytes: Vec<u8>,
}

struct Packet {
    source: Route,
    bytes: Vec<u8>,
}

#[derive(Debug)]
struct Shared {
    service: Service,
    route: Route,
    key: Option<SideChannelKey>,
    outbound: Mutex<mpsc::Sender<Outbound>>,
    traffic: Arc<Traffic>,
    report: Arc<Mutex<MqttReport>>,
    shutdown: watch::Sender<bool>,
}

impl Shared {
    fn poll_datagram(&self, cx: &mut Context<'_>, dst: &CustomAddr, bytes: &[u8]) -> Poll<io::Result<()>> {
        if *self.shutdown.borrow() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "MQTT carrier closed",
            )));
        }
        let target = match route_from_addr(dst, Some(self.service)) {
            Ok(target) => target,
            Err(err) => return Poll::Ready(Err(err)),
        };
        if bytes.is_empty() || bytes.len() > MAX_DATAGRAM {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid MQTT datagram size",
            )));
        }
        let mut sender = self.outbound.lock().unwrap_or_else(|e| e.into_inner());
        match sender.poll_ready(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(_)) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "MQTT carrier driver stopped",
            ))),
            Poll::Ready(Ok(())) => match sender.try_send(Outbound {
                target,
                bytes: bytes.to_vec(),
            }) {
                Ok(()) => Poll::Ready(Ok(())),
                Err(_) => {
                    self.traffic.rejected.fetch_add(1, Ordering::Relaxed);
                    Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "MQTT outbound queue full",
                    )))
                }
            },
        }
    }
}

/// Native MQTT custom signaling transport implementing iroh's [`CustomTransport`].
#[derive(Clone)]
pub struct MqttTransport {
    facility: MqttFacility,
    service: Service,
    route: Route,
    key: Option<SideChannelKey>,
    auth_token: Option<zeroize::Zeroizing<String>>,
    tls_config: Option<Arc<rustls::ClientConfig>>,
    keep_alive: Duration,
    connect_timeout: Duration,
    traffic: Arc<Traffic>,
    report: Arc<Mutex<MqttReport>>,
    addresses: Watchable<Vec<CustomAddr>>,
    shutdown: watch::Sender<bool>,
}

impl std::fmt::Debug for MqttTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MqttTransport")
            .field("logical_id", &self.facility.logical_id)
            .field("native_url", &self.facility.native_url)
            .finish_non_exhaustive()
    }
}

impl MqttTransport {
    pub fn new(facility: MqttFacility, service: Service) -> Self {
        let (shutdown, _) = watch::channel(false);
        Self {
            facility,
            service,
            route: rand::random(),
            key: None,
            auth_token: None,
            tls_config: None,
            keep_alive: Duration::from_secs(20),
            connect_timeout: Duration::from_secs(5),
            traffic: Arc::new(Traffic::default()),
            report: Arc::new(Mutex::new(MqttReport::default())),
            addresses: Watchable::new(Vec::new()),
            shutdown,
        }
    }

    pub fn with_side_channel_key(mut self, key: SideChannelKey) -> Self {
        self.key = Some(key);
        self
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

    pub fn report(&self) -> MqttReport {
        self.report.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn close(&self) {
        let _ = self.shutdown.send(true);
        let _ = self.addresses.set(Vec::new());
    }

    pub fn bind_datagram(&self) -> io::Result<MqttDatagram> {
        Ok(MqttDatagram {
            endpoint: self.bind_endpoint()?,
        })
    }

    fn bind_endpoint(&self) -> io::Result<MqttEndpoint> {
        let (outbound_tx, outbound_rx) = mpsc::channel::<Outbound>(QUEUE_DEPTH);
        let (incoming_tx, incoming_rx) = tokio::sync::mpsc::channel::<Packet>(QUEUE_DEPTH);
        let shared = Arc::new(Shared {
            service: self.service,
            route: self.route,
            key: self.key.clone(),
            outbound: Mutex::new(outbound_tx),
            traffic: self.traffic.clone(),
            report: self.report.clone(),
            shutdown: self.shutdown.clone(),
        });
        let driver_args = DriverArgs {
            url: self.facility.native_url.clone(),
            auth_token: self.auth_token.clone(),
            tls_config: self.tls_config.clone(),
            keep_alive: self.keep_alive,
            connect_timeout: self.connect_timeout,
            addresses: self.addresses.clone(),
            shared: shared.clone(),
        };
        let stop_rx = self.shutdown.subscribe();
        tokio::spawn(async move {
            let _ = run_mqtt_driver(driver_args, outbound_rx, incoming_tx, stop_rx).await;
        });
        Ok(MqttEndpoint {
            shared,
            addresses: self.addresses.clone(),
            receiver: incoming_rx,
        })
    }
}

struct DriverArgs {
    url: String,
    auth_token: Option<zeroize::Zeroizing<String>>,
    tls_config: Option<Arc<rustls::ClientConfig>>,
    keep_alive: Duration,
    connect_timeout: Duration,
    addresses: Watchable<Vec<CustomAddr>>,
    shared: Arc<Shared>,
}

fn route_topic_for(key: Option<&SideChannelKey>, route: Route) -> String {
    match key {
        Some(k) => blinded_route_topic(k, route),
        None => wire::topic(route),
    }
}

async fn run_mqtt_driver(
    args: DriverArgs,
    mut outbound: mpsc::Receiver<Outbound>,
    incoming: tokio::sync::mpsc::Sender<Packet>,
    mut stop: watch::Receiver<bool>,
) -> io::Result<()> {
    let started = Instant::now();
    let client_id = format!("mc-{}", hex::encode(rand::random::<[u8; 8]>()));
    let mut params = MqttConnectParams::new(client_id, args.keep_alive.as_secs().clamp(5, 120) as u16);
    if let Some(token) = &args.auth_token {
        params.username = Some("miocube".into());
        params.password = Some((**token).clone());
    }
    let conn =
        MqttConnection::connect(&args.url, &params, args.connect_timeout, args.tls_config).await;
    if let Some(mut pw) = params.password.take() {
        zeroize::Zeroize::zeroize(&mut pw);
    }
    let mut conn = conn?;
    {
        let mut rep = args.shared.report.lock().unwrap_or_else(|e| e.into_inner());
        rep.qualification.connack(0)?;
        rep.qualification.subscribe()?;
    }

    let local_topic = route_topic_for(args.shared.key.as_ref(), args.shared.route);
    let early = conn.subscribe(&local_topic, args.connect_timeout).await?;
    {
        let mut rep = args.shared.report.lock().unwrap_or_else(|e| e.into_inner());
        rep.qualification.suback(0)?;
        rep.ready_ms = Some(started.elapsed().as_millis() as u64);
    }
    let _ = args
        .addresses
        .set(vec![address_for(Some(args.shared.service), args.shared.route)]);

    for packet in early {
        dispatch_incoming_packet(&args.shared, &local_topic, packet, &incoming);
    }

    let mut ping_tick = tokio::time::interval(args.keep_alive);
    ping_tick.tick().await;
    let mut awaiting_pong = false;

    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => {
                if *stop.borrow() {
                    let unsub_ok = conn.unsubscribe(&local_topic).await.is_ok();
                    let disc_ok = conn.disconnect().await.is_ok();
                    let mut rep = args.shared.report.lock().unwrap_or_else(|e| e.into_inner());
                    rep.unsubscribe_sent = unsub_ok;
                    rep.disconnect_sent = disc_ok;
                    rep.qualification.retire();
                    let _ = args.addresses.set(Vec::new());
                    return Ok(());
                }
            }
            _ = ping_tick.tick() => {
                if awaiting_pong {
                    let mut rep = args.shared.report.lock().unwrap_or_else(|e| e.into_inner());
                    rep.qualification.retire();
                    let _ = args.addresses.set(Vec::new());
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "MQTT PINGRESP missed"));
                }
                conn.ping().await?;
                awaiting_pong = true;
            }
            item = outbound.next() => {
                let Some(item) = item else { return Ok(()); };
                let framed = wire::encode_datagram(args.shared.route, &item.bytes)?;
                let target_topic = route_topic_for(args.shared.key.as_ref(), item.target);
                let payload = match &args.shared.key {
                    Some(k) => k.seal_payload(b"miocube.mqtt.datagram.v2", target_topic.as_bytes(), &framed)?,
                    None => framed,
                };
                conn.publish(&target_topic, &payload).await?;
                args.shared.traffic.sent.fetch_add(1, Ordering::Relaxed);
                args.shared.traffic.sent_bytes.fetch_add(item.bytes.len() as u64, Ordering::Relaxed);
            }
            packet = conn.recv_packet() => {
                match packet? {
                    MqttPacket::PingResp => awaiting_pong = false,
                    other => dispatch_incoming_packet(&args.shared, &local_topic, other, &incoming),
                }
            }
        }
    }
}

fn dispatch_incoming_packet(
    shared: &Shared,
    local_topic: &str,
    packet: MqttPacket,
    incoming: &tokio::sync::mpsc::Sender<Packet>,
) {
    let MqttPacket::Publish { topic, payload, .. } = packet else {
        return;
    };
    if topic != local_topic {
        return;
    }
    let decoded_bytes = match &shared.key {
        Some(k) => match k.open_payload(b"miocube.mqtt.datagram.v2", local_topic.as_bytes(), &payload)
        {
            Ok(plain) => plain,
            Err(_) => {
                shared.traffic.rejected.fetch_add(1, Ordering::Relaxed);
                return;
            }
        },
        None => payload,
    };
    let Ok((source, bytes)) = wire::decode_datagram(&decoded_bytes) else {
        shared.traffic.rejected.fetch_add(1, Ordering::Relaxed);
        return;
    };
    let len = bytes.len() as u64;
    if incoming.try_send(Packet { source, bytes }).is_ok() {
        shared.traffic.received.fetch_add(1, Ordering::Relaxed);
        shared.traffic.received_bytes.fetch_add(len, Ordering::Relaxed);
    } else {
        shared.traffic.rejected.fetch_add(1, Ordering::Relaxed);
    }
}

impl CustomTransport for MqttTransport {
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
struct MqttEndpoint {
    shared: Arc<Shared>,
    addresses: Watchable<Vec<CustomAddr>>,
    receiver: tokio::sync::mpsc::Receiver<Packet>,
}

impl Drop for MqttEndpoint {
    fn drop(&mut self) {
        let _ = self.shared.shutdown.send(true);
    }
}

/// Direct datagram handle for tests and standalone MQTT signaling consumers.
pub struct MqttDatagram {
    endpoint: MqttEndpoint,
}

impl MqttDatagram {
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
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "MQTT carrier closed"))?;
        Ok((address_for(Some(self.endpoint.shared.service), pkt.source), pkt.bytes))
    }
}

impl CustomEndpoint for MqttEndpoint {
    fn watch_local_addrs(&self) -> Direct<Vec<CustomAddr>> {
        self.addresses.watch()
    }

    fn create_sender(&self) -> Arc<dyn CustomSender> {
        Arc::new(MqttSender(self.shared.clone()))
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
                        "MQTT carrier closed",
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
struct MqttSender(Arc<Shared>);

impl CustomSender for MqttSender {
    fn is_valid_send_addr(&self, addr: &CustomAddr) -> bool {
        route_from_addr(addr, Some(self.0.service)).is_ok()
    }

    fn can_bootstrap_connection(&self, addr: &CustomAddr) -> bool {
        self.is_valid_send_addr(addr)
            && self.0.report.lock().unwrap_or_else(|e| e.into_inner()).qualification.ready()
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

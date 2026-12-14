//! Shared bounded TCP byte-stream and UDP datagram forwarding wire contract.
use crate::{
    data_stream::DataStream,
    service_policy::{Service, ServiceAccess},
};
use p2panda_core::VerifyingKey;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
};

pub const TCP_ALPN: &[u8] = b"miocube/tcp-forward/1";
pub const UDP_ALPN: &[u8] = b"miocube/udp-forward/1";
pub const MAX_DATAGRAM: usize = 65507;
pub const MAX_EXCHANGE: usize = 60 * 1024;

/// Only carrier interruption starts this clock. Healthy application backpressure
/// (including clipboard consumption and Verified) belongs to its activity/lease.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChannelPolicy {
    pub recovery_ms: u64,
}
impl Default for ChannelPolicy {
    fn default() -> Self {
        Self {
            recovery_ms: 60_000,
        }
    }
}
impl ChannelPolicy {
    pub fn recovery_window(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.recovery_ms)
    }

    pub fn validate(&self) -> io::Result<()> {
        if self.recovery_window().is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid business channel limits",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    Tcp,
    Udp,
}
impl Protocol {
    pub fn service(self) -> Service {
        match self {
            Self::Tcp => Service::TcpForward,
            Self::Udp => Service::UdpForward,
        }
    }
    pub fn alpn(self) -> &'static [u8] {
        match self {
            Self::Tcp => TCP_ALPN,
            Self::Udp => UDP_ALPN,
        }
    }
    pub fn from_alpn(alpn: &[u8]) -> Option<Self> {
        match alpn {
            TCP_ALPN => Some(Self::Tcp),
            UDP_ALPN => Some(Self::Udp),
            _ => None,
        }
    }
}

/// Provider-side rule namespace, independent of the forwarding wire protocol.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServeProtocol {
    Tcp,
    WebTcp,
    Udp,
}

impl From<Protocol> for ServeProtocol {
    fn from(protocol: Protocol) -> Self {
        match protocol {
            Protocol::Tcp => Self::Tcp,
            Protocol::Udp => Self::Udp,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServeRule {
    pub id: String,
    pub name: String,
    pub target: SocketAddr,
    pub protocol: ServeProtocol,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub allowed_peers: BTreeSet<VerifyingKey>,
}

impl ServeRule {
    pub fn new(id: String, name: String, target: SocketAddr, protocol: ServeProtocol) -> Self {
        Self {
            id,
            name,
            target,
            protocol,
            enabled: false,
            allowed_peers: BTreeSet::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ServeRuleError {
    #[error("serve rules require an ID and a nonzero loopback target")]
    InvalidRule,
    #[error("serve rule ID or protocol and target already exists")]
    DuplicateRule,
    #[error("too many serve rules for this protocol")]
    TooManyRules,
    #[error("unknown serve rule")]
    UnknownRule,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ServeDeniedReason {
    #[error("forward target is not registered")]
    TargetNotExposed,
    #[error("serve rule is disabled")]
    RuleDisabled,
    #[error("device is not allowed by the serve rule")]
    PeerNotAllowed,
}

/// Local provider rules. Validated on both insertion and deserialization.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Vec<ServeRule>")]
pub struct ServeWhitelist(Vec<ServeRule>);

impl TryFrom<Vec<ServeRule>> for ServeWhitelist {
    type Error = ServeRuleError;

    fn try_from(rules: Vec<ServeRule>) -> Result<Self, Self::Error> {
        let mut whitelist = Self::default();
        for rule in rules {
            whitelist.add(rule)?;
        }
        Ok(whitelist)
    }
}

impl ServeWhitelist {
    /// Snapshot both saved switches together. LocalAPI adapts these same
    /// summaries; neither switch describes the runtime reachability of a target.
    pub fn summaries(
        &self,
        master: impl Fn(ServeProtocol) -> bool,
    ) -> Vec<miocube_types::host_ipc::ServeRuleSummary> {
        use miocube_types::host_ipc::{ServeRuleProtocol, ServeRuleSummary};
        self.0
            .iter()
            .map(|rule| ServeRuleSummary {
                id: rule.id.clone(),
                name: rule.name.clone(),
                target: rule.target,
                protocol: match rule.protocol {
                    ServeProtocol::Tcp => ServeRuleProtocol::Tcp,
                    ServeProtocol::WebTcp => ServeRuleProtocol::WebTcp,
                    ServeProtocol::Udp => ServeRuleProtocol::Udp,
                },
                enabled: rule.enabled,
                master_enabled: master(rule.protocol),
                allowed_peers: rule
                    .allowed_peers
                    .iter()
                    .map(|peer| miocube_types::NodeId::from_bytes(*peer.as_bytes()))
                    .collect(),
            })
            .collect()
    }

    pub fn rules(&self) -> &[ServeRule] {
        &self.0
    }

    pub fn add(&mut self, rule: ServeRule) -> Result<(), ServeRuleError> {
        if rule.id.trim().is_empty() || rule.target.port() == 0 || !rule.target.ip().is_loopback() {
            return Err(ServeRuleError::InvalidRule);
        }
        if self.0.iter().any(|existing| {
            existing.id == rule.id
                || existing.protocol == rule.protocol && existing.target == rule.target
        }) {
            return Err(ServeRuleError::DuplicateRule);
        }
        if self
            .0
            .iter()
            .filter(|existing| existing.protocol == rule.protocol)
            .count()
            >= 32
        {
            return Err(ServeRuleError::TooManyRules);
        }
        self.0.push(rule);
        Ok(())
    }

    pub fn remove(&mut self, id: &str) -> Option<ServeRule> {
        let index = self.0.iter().position(|rule| rule.id == id)?;
        Some(self.0.remove(index))
    }

    fn rule_mut(&mut self, id: &str) -> Result<&mut ServeRule, ServeRuleError> {
        self.0
            .iter_mut()
            .find(|rule| rule.id == id)
            .ok_or(ServeRuleError::UnknownRule)
    }

    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> Result<(), ServeRuleError> {
        self.rule_mut(id)?.enabled = enabled;
        Ok(())
    }

    pub fn allow_peer(&mut self, id: &str, peer: VerifyingKey) -> Result<bool, ServeRuleError> {
        Ok(self.rule_mut(id)?.allowed_peers.insert(peer))
    }

    pub fn revoke_peer(&mut self, id: &str, peer: VerifyingKey) -> Result<bool, ServeRuleError> {
        Ok(self.rule_mut(id)?.allowed_peers.remove(&peer))
    }

    /// Check a TCP target without dialing or resolving a DNS name. The
    /// `localhost` spelling denotes IPv4 loopback; IPv6 uses its literal.
    pub fn check_serve_access(
        &self,
        peer: VerifyingKey,
        target_host: &str,
        target_port: u16,
    ) -> Result<(), ServeDeniedReason> {
        let host = if target_host.eq_ignore_ascii_case("localhost") {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            target_host
                .parse()
                .map_err(|_| ServeDeniedReason::TargetNotExposed)?
        };
        self.authorize_target(peer, SocketAddr::new(host, target_port), ServeProtocol::Tcp)
            .map(|_| ())
    }

    pub fn authorize_target(
        &self,
        peer: VerifyingKey,
        target: SocketAddr,
        protocol: ServeProtocol,
    ) -> Result<&ServeRule, ServeDeniedReason> {
        let rule = self
            .0
            .iter()
            .find(|rule| rule.target == target && rule.protocol == protocol)
            .ok_or(ServeDeniedReason::TargetNotExposed)?;
        if !rule.enabled {
            return Err(ServeDeniedReason::RuleDisabled);
        }
        if !rule.allowed_peers.contains(&peer) {
            return Err(ServeDeniedReason::PeerNotAllowed);
        }
        Ok(rule)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelOrigin {
    pub connection: [u8; 32],
    pub stream: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelRequest {
    pub origin: ChannelOrigin,
    pub id: String,
    pub resume: bool,
    #[serde(default)]
    pub generation: u64,
}

/// Opening result is independent of which carrier currently owns the IO.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelReady {
    Connected { attached: bool },
    Ended,
    OpenOutcomeUnknown,
    Busy,
    Rejected,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Open {
    pub target: SocketAddr,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<ChannelRequest>,
    /// Some(0) is a bounded TCP operation, never a transparent bridge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcp_response_bytes: Option<usize>,
}

impl Open {
    /// Check the unpaired opening before connecting to the target.
    pub fn validate(&self, protocol: Protocol) -> io::Result<()> {
        if self.channel.is_some()
            || self
                .tcp_response_bytes
                .is_some_and(|len| protocol != Protocol::Tcp || len > MAX_EXCHANGE)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }
}

/// Only an exchange can finish its response after the caller's request EOF:
/// the caller keeps its write half open until it has read the required reply.
#[derive(Copy, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TcpMode {
    #[default]
    Stream,
    Exchange,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberTcpOpen {
    pub target: SocketAddr,
    pub channel: ChannelRequest,
    #[serde(default)]
    pub mode: TcpMode,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ready {
    pub connected: bool,
}

/// Admission can support either direction. Only the actual provider authorizes
/// target effects; a consumer need not enable its own unrelated provider.
pub fn peer_permitted(access: &ServiceAccess, peer: VerifyingKey, protocol: Protocol) -> bool {
    access.can_contact_service(protocol.service(), peer)
}

pub async fn open(
    connection: &iroh::endpoint::Connection,
    target: SocketAddr,
) -> io::Result<DataStream> {
    open_on_stream(DataStream::open(connection).await?, target).await
}

pub async fn open_on_stream(stream: DataStream, target: SocketAddr) -> io::Result<DataStream> {
    open_target(stream, target, None).await
}

async fn open_target(
    mut stream: DataStream,
    target: SocketAddr,
    tcp_response_bytes: Option<usize>,
) -> io::Result<DataStream> {
    stream
        .write_control(&Open {
            target,
            channel: None,
            tcp_response_bytes,
        })
        .await?;
    if !stream.read_control::<Ready>().await?.connected {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "forward target unavailable",
        ));
    }
    Ok(stream)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Exchange {
    Tcp { response_bytes: usize },
    Udp,
}

impl Exchange {
    pub fn protocol(self) -> Protocol {
        match self {
            Self::Tcp { .. } => Protocol::Tcp,
            Self::Udp => Protocol::Udp,
        }
    }

    pub fn validate(self, payload: &[u8]) -> io::Result<()> {
        if payload.len() > MAX_EXCHANGE
            || matches!(self, Self::Tcp { response_bytes } if response_bytes > MAX_EXCHANGE)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "exchange too large",
            ));
        }
        Ok(())
    }
}

/// Pass a fresh scoped stream. Opening in exchange mode prevents a transparent
/// bridge's unsolicited target bytes from being mistaken for delivery receipts.
pub async fn exchange(
    stream: DataStream,
    target: SocketAddr,
    payload: &[u8],
    operation: Exchange,
) -> io::Result<Vec<u8>> {
    operation.validate(payload)?;
    let expected = match operation {
        Exchange::Tcp { response_bytes } => Some(response_bytes),
        Exchange::Udp => None,
    };
    let mut stream = open_target(stream, target, expected).await?;
    stream.write_chunk(payload).await?;
    let response = stream.read_chunk().await?;
    if let Some(expected) = expected {
        if response.len() != expected {
            return Err(io::ErrorKind::InvalidData.into());
        }
        stream.finish()?;
        // A separate empty record proves target shutdown, even for zero bytes.
        if !stream.read_chunk().await?.is_empty() || stream.read_chunk_or_end().await?.is_some() {
            return Err(io::ErrorKind::InvalidData.into());
        }
    } else if response.len() > MAX_EXCHANGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "response too large",
        ));
    }
    Ok(response)
}

/// Bridge one authorized unbounded TCP flow on a scoped stream. Progress in
/// either direction keeps the flow alive. Each write still has its own stall
/// limit. A clean FIN closes only its write half; dropping the bridge cancels
/// the carrier, as does a timeout or I/O error.
#[cfg(not(target_arch = "wasm32"))]
pub async fn bridge_tcp(
    stream: DataStream,
    socket: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
) -> io::Result<()> {
    use std::time::Duration;
    const IDLE: Duration = Duration::from_secs(60);
    const WRITE_TIMEOUT: Duration = Duration::from_secs(60);
    bridge_tcp_with_timeouts(stream, socket, IDLE, WRITE_TIMEOUT).await
}

#[cfg(not(target_arch = "wasm32"))]
async fn bridge_tcp_with_timeouts(
    stream: DataStream,
    socket: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    idle: std::time::Duration,
    write_timeout: std::time::Duration,
) -> io::Result<()> {
    use crate::data_stream::{CHUNK_BYTES, DataReader, DataWriter};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        time::{Instant, sleep_until, timeout},
    };

    struct Carrier {
        outgoing: DataWriter,
        incoming: DataReader,
        complete: bool,
    }

    impl Drop for Carrier {
        fn drop(&mut self) {
            if !self.complete {
                self.outgoing.cancel();
                self.incoming.cancel();
            }
        }
    }

    let (outgoing, incoming) = stream.split();
    let mut carrier = Carrier {
        outgoing,
        incoming,
        complete: false,
    };
    let Carrier {
        outgoing, incoming, ..
    } = &mut carrier;
    let (mut local_read, mut local_write) = tokio::io::split(socket);
    // Both pumps share one timestamp. Only the deadline waiter reads it; a
    // later activity needs no timer wakeup until the old deadline is reached.
    let activity = std::sync::Mutex::new(Instant::now());
    let delivered = || *activity.lock().expect("TCP activity") = Instant::now();
    let idle_wait = async {
        loop {
            let deadline = *activity.lock().expect("TCP activity") + idle;
            if Instant::now() >= deadline {
                return Err::<(), _>(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "forwarded TCP flow idle",
                ));
            }
            sleep_until(deadline).await;
        }
    };
    let upload = async {
        let mut buffer = vec![0; CHUNK_BYTES];
        loop {
            let count = local_read.read(&mut buffer).await?;
            if count == 0 {
                return outgoing.finish();
            }
            timeout(
                write_timeout,
                outgoing.write_chunk_without_timeout(&buffer[..count]),
            )
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "forwarded TCP carrier write stalled",
                )
            })??;
            delivered();
        }
    };
    let download = async {
        while let Some(bytes) = incoming.read_chunk_without_timeout().await? {
            if !bytes.is_empty() {
                timeout(write_timeout, local_write.write_all(&bytes))
                    .await
                    .map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::TimedOut,
                            "forwarded TCP socket write stalled",
                        )
                    })??;
                delivered();
            }
        }
        timeout(write_timeout, local_write.shutdown())
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "forwarded TCP socket shutdown stalled",
                )
            })?
    };
    tokio::select! {
        biased;
        result = async { tokio::try_join!(upload, download).map(|_| ()) } => result?,
        result = idle_wait => result?,
    };
    carrier.complete = true;
    Ok(())
}

/// After authorization, target connect and Ready, deliver exactly one request
/// to the original socket. Never issue the receipt on a reset or short reply.
#[cfg(not(target_arch = "wasm32"))]
pub async fn serve_tcp_exchange(
    stream: DataStream,
    target: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    response_bytes: usize,
) -> io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    if response_bytes > MAX_EXCHANGE {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let (mut output, mut input) = stream.split();
    let (mut read, mut write) = tokio::io::split(target);
    let operation = async {
        let delivered = tokio_util::sync::CancellationToken::new();
        let request = async {
            let bytes = input.read_chunk().await?;
            if bytes.len() > MAX_EXCHANGE {
                return Err(io::ErrorKind::InvalidData.into());
            }
            write.write_all(&bytes).await?;
            if input.read_chunk_or_end().await?.is_some() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            write.shutdown().await?;
            delivered.cancel();
            Ok::<_, io::Error>(())
        };
        let response = async {
            let mut bytes = vec![0; response_bytes];
            read.read_exact(&mut bytes).await?;
            output.write_chunk(&bytes).await?;
            // Drain surplus data so a target that writes first can still read
            // the request. Completion never requires the target to close.
            let mut sink = tokio::io::sink();
            tokio::select! {
                biased;
                _ = delivered.cancelled() => {}
                result = tokio::io::copy(&mut read, &mut sink) => { result?; }
            }
            Ok::<_, io::Error>(())
        };
        tokio::try_join!(request, response)?;
        output.write_chunk(&[]).await?;
        output.finish()
    };
    let result = n0_future::time::timeout(std::time::Duration::from_secs(60), operation)
        .await
        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()));
    if result.is_err() {
        output.cancel();
        input.cancel();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use p2panda_core::SigningKey;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn either_tcp_direction_keeps_one_flow_alive_through_an_idle_period() {
        use std::time::Duration;
        use tokio::time::{sleep, timeout};

        for upload_only in [false, true] {
            let (socket, mut app) = tokio::io::duplex(128);
            let (stream, mut read, mut write) = DataStream::local(128);
            let idle = Duration::from_millis(100);
            let bridge = bridge_tcp_with_timeouts(stream, socket, idle, Duration::from_secs(1));
            let exchange = async {
                // Keep one write half open and silent longer than the idle
                // interval, then send bytes in that direction too.
                for byte in 0..8 {
                    if upload_only {
                        app.write_all(&[byte]).await.unwrap();
                        assert_eq!(read.read_u32().await.unwrap(), 1);
                        assert_eq!(read.read_u8().await.unwrap(), byte);
                    } else {
                        write.write_all(&[0, 0, 0, 1, byte]).await.unwrap();
                        assert_eq!(app.read_u8().await.unwrap(), byte);
                    }
                    sleep(Duration::from_millis(20)).await;
                }

                if upload_only {
                    app.shutdown().await.unwrap();
                    assert_eq!(read.read(&mut [0]).await.unwrap(), 0);
                    write.write_all(b"\0\0\0\x01r").await.unwrap();
                    assert_eq!(app.read_u8().await.unwrap(), b'r');
                    write.shutdown().await.unwrap();
                } else {
                    write.shutdown().await.unwrap();
                    assert_eq!(app.read(&mut [0]).await.unwrap(), 0);
                    app.write_all(b"r").await.unwrap();
                    assert_eq!(read.read_u32().await.unwrap(), 1);
                    assert_eq!(read.read_u8().await.unwrap(), b'r');
                    app.shutdown().await.unwrap();
                }
            };
            let (result, ()) = timeout(Duration::from_secs(2), async {
                tokio::join!(bridge, exchange)
            })
            .await
            .unwrap();
            result.unwrap();
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn guest_tcp_distinguishes_silence_a_blocked_write_and_cancellation() {
        use std::time::Duration;

        let short = Duration::from_millis(20);
        let long = Duration::from_secs(1);
        let (socket, _app) = tokio::io::duplex(1);
        let (stream, _read, _write) = DataStream::local(64);
        let idle = bridge_tcp_with_timeouts(stream, socket, short, long)
            .await
            .unwrap_err();
        assert_eq!(idle.kind(), io::ErrorKind::TimedOut);
        assert_eq!(idle.to_string(), "forwarded TCP flow idle");

        let (socket, _app) = tokio::io::duplex(1);
        let (stream, _read, mut write) = DataStream::local(64);
        write.write_all(b"\0\0\0\x02ab").await.unwrap();
        let stalled = bridge_tcp_with_timeouts(stream, socket, long, short)
            .await
            .unwrap_err();
        assert_eq!(stalled.kind(), io::ErrorKind::TimedOut);
        assert_eq!(stalled.to_string(), "forwarded TCP socket write stalled");

        let (socket, mut app) = tokio::io::duplex(1);
        let (stream, mut read, mut write) = DataStream::local(64);
        let mut bridge = Box::pin(bridge_tcp(stream, socket));
        assert!(futures_util::poll!(bridge.as_mut()).is_pending());
        drop(bridge);
        assert_eq!(app.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(read.read(&mut [0]).await.unwrap(), 0);
        assert!(write.write_all(b"x").await.is_err());
    }

    #[test]
    fn serve_whitelist_denies_unlisted_targets_disabled_rules_and_unlisted_peers() {
        let peer = SigningKey::generate().verifying_key();
        let other = SigningKey::generate().verifying_key();
        let mut serve = ServeWhitelist::default();
        let target = "127.0.0.1:8080".parse().unwrap();
        assert_eq!(
            serve.check_serve_access(peer, "localhost", 6379),
            Err(ServeDeniedReason::TargetNotExposed)
        );
        serve
            .add(ServeRule::new(
                "web".into(),
                "Development web server".into(),
                target,
                ServeProtocol::Tcp,
            ))
            .unwrap();
        assert_eq!(
            serve.check_serve_access(peer, "localhost", 8080),
            Err(ServeDeniedReason::RuleDisabled)
        );
        let disabled = &serve.summaries(|_| true)[0];
        assert!(!disabled.enabled && disabled.master_enabled);
        serve.set_enabled("web", true).unwrap();
        for requester in [peer, other] {
            assert_eq!(
                serve.check_serve_access(requester, "localhost", 8080),
                Err(ServeDeniedReason::PeerNotAllowed)
            );
        }
        let entry = &serve.summaries(|_| false)[0];
        assert!(entry.enabled && !entry.master_enabled);
        assert!(serve.allow_peer("web", peer).unwrap());
        assert_eq!(serve.check_serve_access(peer, "localhost", 8080), Ok(()));
        assert_eq!(
            serve.check_serve_access(other, "127.0.0.1", 8080),
            Err(ServeDeniedReason::PeerNotAllowed)
        );
        for (host, port) in [("localhost", 6379), ("::1", 8080), ("example.test", 8080)] {
            assert_eq!(
                serve.check_serve_access(peer, host, port),
                Err(ServeDeniedReason::TargetNotExposed)
            );
        }
        for protocol in [ServeProtocol::WebTcp, ServeProtocol::Udp] {
            assert_eq!(
                serve.authorize_target(peer, target, protocol),
                Err(ServeDeniedReason::TargetNotExposed)
            );
        }
        assert!(serve.revoke_peer("web", peer).unwrap());
        assert_eq!(
            serve.check_serve_access(peer, "localhost", 8080),
            Err(ServeDeniedReason::PeerNotAllowed)
        );
        serve.remove("web").unwrap();
        assert_eq!(
            serve.check_serve_access(peer, "localhost", 8080),
            Err(ServeDeniedReason::TargetNotExposed)
        );
    }

    #[test]
    fn serve_deserialization_defaults_to_no_grants_and_validates_targets() {
        let json = r#"[{"id":"redis","name":"Redis","target":"[::1]:6379","protocol":"tcp"}]"#;
        let serve: ServeWhitelist = serde_json::from_str(json).unwrap();
        let [rule] = serve.rules() else {
            panic!("expected one serve rule")
        };
        assert!(!rule.enabled && rule.allowed_peers.is_empty());
        let serialized = serde_json::to_string(&serve).unwrap();
        assert_eq!(
            serde_json::from_str::<ServeWhitelist>(&serialized).unwrap(),
            serve
        );
        for target in ["0.0.0.0:6379", "192.0.2.1:6379", "127.0.0.1:0"] {
            assert!(
                serde_json::from_str::<ServeWhitelist>(&json.replace("[::1]:6379", target))
                    .is_err()
            );
        }
        assert!(
            serde_json::from_str::<ServeWhitelist>(
                r#"[
                {"id":"a","name":"A","target":"127.0.0.1:8000","protocol":"tcp"},
                {"id":"b","name":"B","target":"127.0.0.1:8000","protocol":"tcp"}
            ]"#
            )
            .is_err()
        );
    }

    #[test]
    fn explicit_transport_policy_round_trips_without_resetting_recovery() {
        let policy = ChannelPolicy { recovery_ms: 1500 };
        let saved = serde_json::to_vec(&policy).unwrap();
        let restored: ChannelPolicy = serde_json::from_slice(&saved).unwrap();
        restored.validate().unwrap();
        assert_eq!(
            restored.recovery_window(),
            std::time::Duration::from_millis(1500)
        );
        assert!(ChannelPolicy { recovery_ms: 0 }.validate().is_err());
    }

    async fn ready(writer: &mut tokio::io::DuplexStream) {
        let bytes = serde_json::to_vec(&Ready { connected: true }).unwrap();
        writer.write_u32(bytes.len() as u32).await.unwrap();
        writer.write_all(&bytes).await.unwrap();
    }

    #[tokio::test]
    async fn udp_preserves_the_whole_reply_including_empty() {
        for len in [0, 1, 4097, MAX_EXCHANGE + 1] {
            let (stream, _request, mut response) = DataStream::local(MAX_EXCHANGE + 64);
            ready(&mut response).await;
            response.write_u32(len as u32).await.unwrap();
            response.write_all(&vec![1; len]).await.unwrap();
            let result =
                exchange(stream, "127.0.0.1:99".parse().unwrap(), b"", Exchange::Udp).await;
            if len > MAX_EXCHANGE {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
            } else {
                assert_eq!(result.unwrap(), vec![1; len]);
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn scoped_exchange_waits_for_original_socket_shutdown_after_greeting() {
        for response_bytes in [0, 1, 3] {
            let (client, mut request, mut response) = DataStream::local(256);
            let (provider, mut reply, mut upload) = DataStream::local(256);
            let (socket, mut target) = tokio::io::duplex(4);
            let wire = async {
                let mut header = vec![0; request.read_u32().await.unwrap() as usize];
                request.read_exact(&mut header).await.unwrap();
                let open: Open = serde_json::from_slice(&header).unwrap();
                open.validate(Protocol::Tcp).unwrap();
                assert!(open.validate(Protocol::Udp).is_err());
                assert_eq!(open.tcp_response_bytes, Some(response_bytes));
                ready(&mut response).await;
                let send = async {
                    tokio::io::copy(&mut request, &mut upload).await.unwrap();
                    upload.shutdown().await.unwrap();
                };
                let recv = async {
                    tokio::io::copy(&mut reply, &mut response).await.unwrap();
                    response.shutdown().await.unwrap();
                };
                tokio::join!(send, recv);
            };
            let exchange = exchange(
                client,
                "127.0.0.1:99".parse().unwrap(),
                b"request",
                Exchange::Tcp { response_bytes },
            );
            let peer = async {
                target.write_all(b"hello").await.unwrap();
                let mut bytes = Vec::new();
                target.read_to_end(&mut bytes).await.unwrap();
                assert_eq!(bytes, b"request");
            };
            let (result, served, (), ()) = tokio::join!(
                exchange,
                serve_tcp_exchange(provider, socket, response_bytes),
                wire,
                peer,
            );
            served.unwrap();
            assert_eq!(result.unwrap(), &b"hello"[..response_bytes]);
        }
    }

    #[tokio::test]
    async fn missing_target_receipt_is_not_success() {
        let (stream, _request, mut response) = DataStream::local(256);
        ready(&mut response).await;
        response.write_u32(0).await.unwrap();
        response.shutdown().await.unwrap();
        let result = exchange(
            stream,
            "127.0.0.1:99".parse().unwrap(),
            b"request",
            Exchange::Tcp { response_bytes: 0 },
        )
        .await;
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }
}

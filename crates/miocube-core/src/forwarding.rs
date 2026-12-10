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

pub const TCP_ALPN: &[u8] = b"miopunch/tcp-forward/1";
pub const UDP_ALPN: &[u8] = b"miopunch/udp-forward/1";
pub const MAX_DATAGRAM: usize = 65507;
pub const MAX_EXCHANGE: usize = 60 * 1024;

/// Recovery policy for reliable channels; transport windows belong to QUIC.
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
    pub(crate) fn validate(&self) -> io::Result<()> {
        if self.recovery_ms == 0 {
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
        self.authorize_target(
            peer,
            SocketAddr::new(host, target_port),
            ServeProtocol::Tcp,
        )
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

pub async fn open_on_stream(mut stream: DataStream, target: SocketAddr) -> io::Result<DataStream> {
    stream
        .write_control(&Open {
            target,
            channel: None,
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

/// A bounded one-request/one-response operation useful in a browser, which
/// cannot create a general host listener. TCP callers choose a response length;
/// UDP retains one whole datagram, including an empty datagram.
pub async fn exchange(
    mut stream: DataStream,
    protocol: Protocol,
    payload: &[u8],
    response_bytes: usize,
) -> io::Result<Vec<u8>> {
    if payload.len() > MAX_EXCHANGE || response_bytes > MAX_EXCHANGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "exchange too large",
        ));
    }
    stream.write_chunk(payload).await?;
    let mut response = Vec::new();
    if protocol == Protocol::Tcp && response_bytes == 0 {
        return Ok(response);
    }
    loop {
        let bytes = stream.read_chunk().await?;
        if protocol == Protocol::Udp && bytes.len() > MAX_EXCHANGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "response too large",
            ));
        }
        if protocol == Protocol::Tcp {
            let remaining = response_bytes - response.len();
            response.extend_from_slice(&bytes[..bytes.len().min(remaining)]);
        } else {
            response.extend(bytes);
        }
        if protocol == Protocol::Udp || response.len() >= response_bytes {
            break;
        }
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use p2panda_core::SigningKey;
    use tokio::io::AsyncWriteExt;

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
        serve.add(ServeRule::new("web".into(), "Development web server".into(), target, ServeProtocol::Tcp)).unwrap();
        assert_eq!(
            serve.check_serve_access(peer, "localhost", 8080),
            Err(ServeDeniedReason::RuleDisabled)
        );
        serve.set_enabled("web", true).unwrap();
        for requester in [peer, other] {
            assert_eq!(
                serve.check_serve_access(requester, "localhost", 8080),
                Err(ServeDeniedReason::PeerNotAllowed)
            );
        }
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
        let [rule] = serve.rules() else { panic!("expected one serve rule") };
        assert!(!rule.enabled && rule.allowed_peers.is_empty());
        let serialized = serde_json::to_string(&serve).unwrap();
        assert_eq!(serde_json::from_str::<ServeWhitelist>(&serialized).unwrap(), serve);
        for target in ["0.0.0.0:6379", "192.0.2.1:6379", "127.0.0.1:0"] {
            assert!(serde_json::from_str::<ServeWhitelist>(&json.replace("[::1]:6379", target)).is_err());
        }
        assert!(serde_json::from_str::<ServeWhitelist>(
            r#"[
                {"id":"a","name":"A","target":"127.0.0.1:8000","protocol":"tcp"},
                {"id":"b","name":"B","target":"127.0.0.1:8000","protocol":"tcp"}
            ]"#
        ).is_err());
    }

    #[tokio::test]
    async fn tcp_exchange_handles_zero_and_truncates_the_last_chunk() {
        let (stream, _request, _response) = DataStream::local(128);
        let empty = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            exchange(stream, Protocol::Tcp, b"request", 0),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(empty.is_empty());

        let (stream, _request, mut response) = DataStream::local(128);
        response.write_all(&6u32.to_be_bytes()).await.unwrap();
        response.write_all(b"abcdef").await.unwrap();
        assert_eq!(
            exchange(stream, Protocol::Tcp, b"request", 3)
                .await
                .unwrap(),
            b"abc"
        );
    }
}

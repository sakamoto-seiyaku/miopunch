//! Encrypted MQTT side-channel contact discovery and exponential circuit-breaker backoff.
//!
//! All wire topics are BLAKE3-keyed blinded identifiers and all contact payloads
//! are `XChaCha20Poly1305`-encrypted via [`SideChannelKey`], ensuring public MQTT
//! brokers observe zero plaintext `NetworkId`, `NodeId`, or `SocketAddr`.

use std::{
    io,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use miocube_core::mqtt_datagram::{MqttConnectParams, MqttPacket, SideChannelKey};
use miocube_types::{NodeId, host_ipc::LocalApiSecret};
use serde::{Deserialize, Serialize};

use crate::mqtt_transport::MqttConnection;

const CONTACT_AEAD_PURPOSE: &[u8] = b"miocube.side_channel.contact.v2";
const MAX_DIRECT_ADDRS: usize = 16;
const MAX_RELAY_URLS: usize = 8;
const MAX_OPAQUE_HINT: usize = 512;
const MAX_CONTACT_PLAINTEXT: usize = 1536;

/// Kind of encrypted side-channel contact signaling message.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContactMessageKind {
    Query,
    Reply,
    Offer,
}

/// Encrypted contact signaling payload carried over MQTT or IRC backup channels.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContactPayload {
    pub kind: ContactMessageKind,
    pub sender: NodeId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<NodeId>,
    #[serde(default)]
    pub direct_addrs: Vec<SocketAddr>,
    #[serde(default)]
    pub relay_urls: Vec<String>,
    pub nonce: [u8; 16],
    pub issued_at_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub opaque_hint: Vec<u8>,
}

impl ContactPayload {
    /// Validate bounded payload fields before sealing or after decrypting.
    pub fn validate(&self) -> io::Result<()> {
        if self.direct_addrs.len() > MAX_DIRECT_ADDRS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "contact payload exceeds maximum direct_addrs",
            ));
        }
        if self.relay_urls.len() > MAX_RELAY_URLS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "contact payload exceeds maximum relay_urls",
            ));
        }
        if self.opaque_hint.len() > MAX_OPAQUE_HINT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "contact payload exceeds maximum opaque_hint bytes",
            ));
        }
        Ok(())
    }
}

/// Serialize and encrypt a [`ContactPayload`] with `XChaCha20Poly1305` bound to `channel_aad`.
pub fn seal_contact_payload(
    key: &SideChannelKey,
    channel_aad: &str,
    payload: &ContactPayload,
) -> io::Result<Vec<u8>> {
    payload.validate()?;
    let json = serde_json::to_vec(payload)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    if json.len() > MAX_CONTACT_PLAINTEXT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "contact payload exceeds maximum encoded size",
        ));
    }
    key.seal_payload(CONTACT_AEAD_PURPOSE, channel_aad.as_bytes(), &json)
}

/// Decrypt, authenticate, and deserialize a [`ContactPayload`] bound to `channel_aad`.
pub fn open_contact_payload(
    key: &SideChannelKey,
    channel_aad: &str,
    sealed: &[u8],
) -> io::Result<ContactPayload> {
    let plaintext = key.open_payload(CONTACT_AEAD_PURPOSE, channel_aad.as_bytes(), sealed)?;
    if plaintext.len() > MAX_CONTACT_PLAINTEXT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "decrypted contact payload exceeds maximum size",
        ));
    }
    let payload: ContactPayload = serde_json::from_slice(&plaintext)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    payload.validate()?;
    Ok(payload)
}

/// Exponential circuit-breaker cooldown tracker for side-channel brokers.
///
/// Default schedule: `5s -> 15s -> 60s -> 180s -> 300s` (capped at `300s`).
#[derive(Clone, Debug)]
pub struct DiscoveryBackoff {
    schedule: Vec<Duration>,
    failures: u32,
    next_retry_at: Option<Instant>,
}

impl Default for DiscoveryBackoff {
    fn default() -> Self {
        Self::new()
    }
}

impl DiscoveryBackoff {
    pub fn default_schedule() -> Vec<Duration> {
        vec![
            Duration::from_secs(5),
            Duration::from_secs(15),
            Duration::from_secs(60),
            Duration::from_secs(180),
            Duration::from_secs(300),
        ]
    }

    pub fn new() -> Self {
        Self::with_schedule(Self::default_schedule())
    }

    pub fn with_schedule(schedule: Vec<Duration>) -> Self {
        let schedule = if schedule.is_empty() {
            Self::default_schedule()
        } else {
            schedule
        };
        Self {
            schedule,
            failures: 0,
            next_retry_at: None,
        }
    }

    /// Record a broker failure and return the newly applied cooldown duration.
    pub fn record_failure(&mut self, now: Instant) -> Duration {
        let idx = (self.failures as usize).min(self.schedule.len() - 1);
        let delay = self.schedule[idx];
        self.failures = self.failures.saturating_add(1);
        self.next_retry_at = Some(now + delay);
        delay
    }

    /// Clear cooldown state after a healthy connection or delivery.
    pub fn record_success(&mut self) {
        self.failures = 0;
        self.next_retry_at = None;
    }

    pub fn failures(&self) -> u32 {
        self.failures
    }

    pub fn next_retry_at(&self) -> Option<Instant> {
        self.next_retry_at
    }

    pub fn cooldown_remaining(&self, now: Instant) -> Option<Duration> {
        self.next_retry_at
            .and_then(|until| until.checked_duration_since(now))
            .filter(|rem| !rem.is_zero())
    }

    pub fn is_in_cooldown(&self, now: Instant) -> bool {
        self.cooldown_remaining(now).is_some()
    }
}

/// Configuration for connecting to a single MQTT signaling broker.
#[derive(Clone)]
pub struct MqttBrokerConfig {
    pub url: String,
    pub auth_token: Option<LocalApiSecret>,
    pub keep_alive: Duration,
    pub connect_timeout: Duration,
    pub tls_config: Option<Arc<rustls::ClientConfig>>,
}

impl std::fmt::Debug for MqttBrokerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MqttBrokerConfig")
            .field("url", &self.url)
            .field("has_auth_token", &self.auth_token.is_some())
            .field("keep_alive", &self.keep_alive)
            .field("connect_timeout", &self.connect_timeout)
            .finish()
    }
}

impl MqttBrokerConfig {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            auth_token: None,
            keep_alive: Duration::from_secs(20),
            connect_timeout: Duration::from_secs(5),
            tls_config: None,
        }
    }
}

/// Decrypted contact message received over an MQTT side-channel session.
#[derive(Clone, Debug)]
pub struct ReceivedMqttContact {
    pub payload: ContactPayload,
    pub topic: String,
    pub received_at: Instant,
}

/// Live encrypted MQTT contact session subscribed to a single blinded topic.
pub struct MqttContactSession {
    conn: MqttConnection,
    key: SideChannelKey,
    topic: String,
    keep_alive: Duration,
    pending_early: std::collections::VecDeque<ReceivedMqttContact>,
    last_ping_sent: Instant,
    awaiting_pong: bool,
}

impl MqttContactSession {
    /// Connect to `config.url`, authenticate with optional `auth_token`, and
    /// subscribe to the blinded contact topic derived from `key` and `target_node`.
    pub async fn connect(
        config: &MqttBrokerConfig,
        key: &SideChannelKey,
        target_node: Option<NodeId>,
    ) -> io::Result<Self> {
        let client_id = format!("mc-{}", hex::encode(rand::random::<[u8; 8]>()));
        let keep_alive_secs = config.keep_alive.as_secs().clamp(1, 120) as u16;
        let mut params = MqttConnectParams::new(client_id, keep_alive_secs);
        if let Some(token) = &config.auth_token {
            params.username = Some("miocube".into());
            params.password = Some(token.as_str().to_owned());
        }
        let mut conn = MqttConnection::connect(
            &config.url,
            &params,
            config.connect_timeout,
            config.tls_config.clone(),
        )
        .await?;
        let topic = key.mqtt_contact_topic(target_node.as_ref().map(|n| n.as_bytes()));
        let early = conn.subscribe(&topic, config.connect_timeout).await?;

        let mut pending_early = std::collections::VecDeque::new();
        for pkt in early {
            if let MqttPacket::Publish {
                topic: pub_topic,
                payload,
                ..
            } = pkt
                && pub_topic == topic
                && let Ok(contact) = open_contact_payload(key, &topic, &payload)
            {
                pending_early.push_back(ReceivedMqttContact {
                    payload: contact,
                    topic: pub_topic,
                    received_at: Instant::now(),
                });
            }
        }

        Ok(Self {
            conn,
            key: key.clone(),
            topic,
            keep_alive: config.keep_alive.max(Duration::from_millis(200)),
            pending_early,
            last_ping_sent: Instant::now(),
            awaiting_pong: false,
        })
    }

    pub fn topic(&self) -> &str {
        &self.topic
    }

    /// Seal and publish `payload` onto this session's blinded topic.
    pub async fn publish(&mut self, payload: &ContactPayload) -> io::Result<()> {
        let sealed = seal_contact_payload(&self.key, &self.topic, payload)?;
        self.conn.publish(&self.topic, &sealed).await
    }

    /// Receive the next authenticated contact payload while maintaining MQTT `PINGREQ`/`PINGRESP` keepalive.
    pub async fn recv_next(&mut self) -> io::Result<ReceivedMqttContact> {
        if let Some(early) = self.pending_early.pop_front() {
            return Ok(early);
        }
        loop {
            let next_ping_at = self.last_ping_sent + self.keep_alive;
            let wait = next_ping_at.saturating_duration_since(Instant::now());
            match tokio::time::timeout(wait, self.conn.recv_packet()).await {
                Ok(Ok(MqttPacket::Publish {
                    topic, payload, ..
                })) => {
                    if topic != self.topic {
                        continue;
                    }
                    if let Ok(contact) = open_contact_payload(&self.key, &self.topic, &payload) {
                        return Ok(ReceivedMqttContact {
                            payload: contact,
                            topic,
                            received_at: Instant::now(),
                        });
                    }
                }
                Ok(Ok(MqttPacket::PingResp)) => {
                    self.awaiting_pong = false;
                }
                Ok(Ok(_)) => {}
                Ok(Err(err)) => return Err(err),
                Err(_) => {
                    if self.awaiting_pong {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "MQTT keepalive PINGRESP timed out",
                        ));
                    }
                    self.conn.ping().await?;
                    self.last_ping_sent = Instant::now();
                    self.awaiting_pong = true;
                }
            }
        }
    }

    /// Gracefully unsubscribe and disconnect from the MQTT broker.
    pub async fn close(&mut self) -> io::Result<()> {
        let _ = self.conn.unsubscribe(&self.topic).await;
        self.conn.disconnect().await
    }
}

/// Initiator one-shot helper: connect to MQTT broker, publish one encrypted
/// [`ContactPayload`] on the blinded topic, and disconnect cleanly.
pub async fn publish_mqtt_contact(
    config: &MqttBrokerConfig,
    key: &SideChannelKey,
    target_node: Option<NodeId>,
    payload: &ContactPayload,
) -> io::Result<()> {
    let client_id = format!("mc-{}", hex::encode(rand::random::<[u8; 8]>()));
    let keep_alive_secs = config.keep_alive.as_secs().clamp(1, 120) as u16;
    let mut params = MqttConnectParams::new(client_id, keep_alive_secs);
    if let Some(token) = &config.auth_token {
        params.username = Some("miocube".into());
        params.password = Some(token.as_str().to_owned());
    }
    let mut conn = MqttConnection::connect(
        &config.url,
        &params,
        config.connect_timeout,
        config.tls_config.clone(),
    )
    .await?;
    let topic = key.mqtt_contact_topic(target_node.as_ref().map(|n| n.as_bytes()));
    let sealed = seal_contact_payload(key, &topic, payload)?;
    tokio::time::timeout(config.connect_timeout, conn.publish(&topic, &sealed))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "MQTT contact publish timed out"))??;
    let _ = tokio::time::timeout(Duration::from_millis(500), conn.disconnect()).await;
    Ok(())
}

/// Initiator helper: subscribe to blinded topic, publish an encrypted query,
/// and await a matching encrypted `Reply` carrying the same nonce from another sender.
pub async fn publish_and_await_mqtt_reply(
    config: &MqttBrokerConfig,
    key: &SideChannelKey,
    target_node: Option<NodeId>,
    query: &ContactPayload,
    reply_timeout: Duration,
) -> io::Result<ContactPayload> {
    let mut session = MqttContactSession::connect(config, key, target_node).await?;
    session.publish(query).await?;
    let deadline = tokio::time::Instant::now() + reply_timeout;
    let result = loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out awaiting encrypted MQTT contact reply",
            ));
        }
        match tokio::time::timeout(remaining, session.recv_next()).await {
            Ok(Ok(received)) => {
                if received.payload.kind == ContactMessageKind::Reply
                    && received.payload.nonce == query.nonce
                    && received.payload.sender != query.sender
                    && target_node.is_none_or(|expected| received.payload.sender == expected)
                {
                    break Ok(received.payload);
                }
            }
            Ok(Err(err)) => break Err(err),
            Err(_) => {
                break Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out awaiting encrypted MQTT contact reply",
                ));
            }
        }
    };
    let _ = tokio::time::timeout(Duration::from_millis(500), session.close()).await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_backoff_progresses_and_resets() {
        let mut backoff = DiscoveryBackoff::new();
        let t0 = Instant::now();
        assert!(!backoff.is_in_cooldown(t0));
        assert_eq!(backoff.record_failure(t0), Duration::from_secs(5));
        assert!(backoff.is_in_cooldown(t0 + Duration::from_secs(1)));
        assert!(!backoff.is_in_cooldown(t0 + Duration::from_secs(5)));

        assert_eq!(
            backoff.record_failure(t0 + Duration::from_secs(5)),
            Duration::from_secs(15)
        );
        assert_eq!(
            backoff.record_failure(t0 + Duration::from_secs(20)),
            Duration::from_secs(60)
        );
        assert_eq!(
            backoff.record_failure(t0 + Duration::from_secs(80)),
            Duration::from_secs(180)
        );
        assert_eq!(
            backoff.record_failure(t0 + Duration::from_secs(260)),
            Duration::from_secs(300)
        );
        assert_eq!(
            backoff.record_failure(t0 + Duration::from_secs(560)),
            Duration::from_secs(300)
        );

        backoff.record_success();
        assert_eq!(backoff.failures(), 0);
        assert!(!backoff.is_in_cooldown(t0 + Duration::from_secs(561)));
    }
}

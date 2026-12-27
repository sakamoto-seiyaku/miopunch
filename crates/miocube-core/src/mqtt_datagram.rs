//! MQTT 3.1.1 wire codec, keyed blinded topic derivation, XChaCha20-Poly1305
//! payload envelopes, and bounded signaling datagram framing.
//!
//! Pure protocol logic shared by native and browser WASM hosts with zero
//! external MQTT client crate dependencies.

use std::io;

use chacha20poly1305::{KeyInit, Tag, XChaCha20Poly1305, XNonce, aead::AeadInPlace};
use iroh_base::CustomAddr;
use miocube_types::NetworkId;
use rand::{TryRng, rngs::SysRng};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::admission_proof::{AdmissionScope, AdmissionSecret};

/// Custom transport identifier (`"miomqtt"` in ASCII hex).
pub const TRANSPORT_ID: u64 = 0x6d696f6d717474;
/// Maximum payload bytes for a signaling datagram.
pub const MAX_DATAGRAM: usize = 2048;
/// Maximum wire MQTT packet size accepted by the codec (16 KiB).
pub const MAX_MQTT_PACKET: usize = 16 * 1024;
/// Bounded queue depth for signaling packets.
pub const QUEUE_DEPTH: usize = 64;

const DATAGRAM_MAGIC: &[u8; 4] = b"MIO1";
const SEALED_MAGIC: &[u8; 4] = b"MCE1";
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;
const SEALED_OVERHEAD: usize = SEALED_MAGIC.len() + NONCE_LEN + TAG_LEN;

pub type Route = [u8; 16];
pub type Service = [u8; 16];

/// Descriptor for an MQTT signaling broker facility.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MqttFacility {
    pub logical_id: String,
    pub native_url: String,
    pub wss_url: String,
}

/// Keyed side-channel material derived from `(NetworkId, AdmissionSecret, generation)`.
///
/// Derives blinded MQTT topics, blinded IRC channels, and purpose-separated
/// `XChaCha20Poly1305` payload keys so public brokers never observe plaintext
/// `NetworkId`, `NodeId`, or `SocketAddr` values.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct SideChannelKey {
    master: [u8; 32],
}

impl std::fmt::Debug for SideChannelKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SideChannelKey([redacted])")
    }
}

impl SideChannelKey {
    /// Derive side-channel key material from raw 32-byte network ID, 32-byte secret, and generation.
    pub fn derive(network_id: &[u8; 32], secret: &[u8; 32], generation: u64) -> Self {
        let mut hasher = blake3::Hasher::new_keyed(secret);
        hasher.update(b"miocube.side_channel.master.v2");
        hasher.update(network_id);
        hasher.update(&generation.to_be_bytes());
        let master = *hasher.finalize().as_bytes();
        Self { master }
    }

    /// Derive from an [`AdmissionScope`] and [`AdmissionSecret`].
    pub fn from_admission(scope: &AdmissionScope, secret: &AdmissionSecret) -> Self {
        Self::derive(
            scope.network_id(),
            secret.saved_bytes(),
            scope.secret_generation(),
        )
    }

    /// Derive from a typed [`NetworkId`], [`AdmissionSecret`], and credential generation.
    pub fn from_network_id(
        network_id: &NetworkId,
        secret: &AdmissionSecret,
        generation: u64,
    ) -> Self {
        let mut digest = blake3::Hasher::new();
        digest.update(b"miocube.network_id.v1");
        digest.update(network_id.root.as_bytes());
        digest.update(network_id.genesis.as_bytes());
        let net_bytes = *digest.finalize().as_bytes();
        Self::derive(&net_bytes, secret.saved_bytes(), generation)
    }

    /// Derive a 32-byte purpose-bound keyed digest.
    pub fn keyed_tag(&self, purpose: &[u8], input: &[u8]) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new_keyed(&self.master);
        hasher.update(&(purpose.len() as u32).to_be_bytes());
        hasher.update(purpose);
        hasher.update(input);
        *hasher.finalize().as_bytes()
    }

    /// Blinded MQTT topic prefix (`"mc/v2/<24-hex>"`) containing zero plaintext network identity.
    pub fn mqtt_topic_prefix(&self) -> String {
        let tag = self.keyed_tag(b"miocube.mqtt.prefix.v2", b"");
        format!("mc/v2/{}", hex::encode(&tag[..12]))
    }

    /// Blinded MQTT topic for encrypted contact signaling.
    ///
    /// When `target_node` is `Some`, the topic is further keyed by the target node
    /// without exposing the raw `NodeId` on the wire.
    pub fn mqtt_contact_topic(&self, target_node: Option<&[u8; 32]>) -> String {
        let prefix = self.mqtt_topic_prefix();
        let leaf = match target_node {
            Some(node) => self.keyed_tag(b"miocube.mqtt.contact.node.v2", node),
            None => self.keyed_tag(b"miocube.mqtt.contact.net.v2", b""),
        };
        format!("{prefix}/c/{}", hex::encode(&leaf[..8]))
    }

    /// Blinded MQTT topic for a 16-byte custom datagram route.
    pub fn mqtt_route_topic(&self, route: Route) -> String {
        let prefix = self.mqtt_topic_prefix();
        let leaf = self.keyed_tag(b"miocube.mqtt.route.v2", &route);
        format!("{prefix}/r/{}", hex::encode(&leaf[..8]))
    }

    /// Encrypt and authenticate `plaintext` with `XChaCha20Poly1305` bound to `purpose` and `aad`.
    ///
    /// Wire layout: `"MCE1"` (4B) || `nonce` (24B) || `ciphertext` || `tag` (16B).
    pub fn seal_payload(&self, purpose: &[u8], aad: &[u8], plaintext: &[u8]) -> io::Result<Vec<u8>> {
        if plaintext.is_empty() || plaintext.len() > MAX_MQTT_PACKET.saturating_sub(SEALED_OVERHEAD)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid side-channel plaintext size",
            ));
        }
        let key = Zeroizing::new(self.keyed_tag(b"miocube.side_channel.aead.v2", purpose));
        let mut nonce = [0u8; NONCE_LEN];
        SysRng
            .try_fill_bytes(&mut nonce)
            .map_err(|err| io::Error::other(format!("random nonce unavailable: {err}")))?;

        let mut buffer = Vec::with_capacity(SEALED_OVERHEAD + plaintext.len());
        buffer.extend_from_slice(SEALED_MAGIC);
        buffer.extend_from_slice(&nonce);
        let ct_start = buffer.len();
        buffer.extend_from_slice(plaintext);

        let full_aad = build_aad(purpose, aad);
        let cipher = XChaCha20Poly1305::new((&*key).into());
        let tag = cipher
            .encrypt_in_place_detached(
                XNonce::from_slice(&nonce),
                &full_aad,
                &mut buffer[ct_start..],
            )
            .map_err(|_| io::Error::other("side-channel encryption failed"))?;
        buffer.extend_from_slice(&tag);
        Ok(buffer)
    }

    /// Authenticate and decrypt an `"MCE1"` envelope produced by [`Self::seal_payload`].
    pub fn open_payload(&self, purpose: &[u8], aad: &[u8], sealed: &[u8]) -> io::Result<Vec<u8>> {
        if sealed.len() <= SEALED_OVERHEAD
            || sealed.len() > MAX_MQTT_PACKET
            || &sealed[..4] != SEALED_MAGIC
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid encrypted side-channel envelope",
            ));
        }
        let nonce = &sealed[4..4 + NONCE_LEN];
        let tag_start = sealed.len() - TAG_LEN;
        let tag = Tag::from_slice(&sealed[tag_start..]);
        let mut plaintext = sealed[4 + NONCE_LEN..tag_start].to_vec();

        let key = Zeroizing::new(self.keyed_tag(b"miocube.side_channel.aead.v2", purpose));
        let full_aad = build_aad(purpose, aad);
        let cipher = XChaCha20Poly1305::new((&*key).into());
        cipher
            .decrypt_in_place_detached(XNonce::from_slice(nonce), &full_aad, &mut plaintext, tag)
            .map_err(|_| {
                plaintext.zeroize();
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "side-channel envelope authentication failed",
                )
            })?;
        Ok(plaintext)
    }
}

fn build_aad(purpose: &[u8], aad: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 4 + purpose.len() + aad.len());
    out.extend_from_slice(SEALED_MAGIC);
    out.extend_from_slice(&(purpose.len() as u32).to_be_bytes());
    out.extend_from_slice(purpose);
    out.extend_from_slice(aad);
    out
}

/// MQTT broker connection qualification state machine.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Qualification {
    pub connack_code: Option<u8>,
    pub suback_code: Option<u8>,
    pub events: Vec<String>,
    subscribe_requested: bool,
    connected: bool,
    ready: bool,
    retired: bool,
}

impl Qualification {
    pub fn connack(&mut self, code: u8) -> io::Result<()> {
        self.connack_code = Some(code);
        self.events.push(format!("connack:{code}"));
        if code != 0 {
            self.connected = false;
            self.ready = false;
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("MQTT CONNACK rejected: {code}"),
            ));
        }
        self.connected = true;
        Ok(())
    }

    pub fn subscribe(&mut self) -> io::Result<()> {
        if !self.connected || self.retired {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "MQTT SUBSCRIBE before CONNACK",
            ));
        }
        self.subscribe_requested = true;
        self.events.push("subscribe".into());
        Ok(())
    }

    pub fn suback(&mut self, code: u8) -> io::Result<()> {
        self.suback_code = Some(code);
        self.events.push(format!("suback:{code}"));
        if !self.connected || !self.subscribe_requested || self.retired {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MQTT SUBACK out of order",
            ));
        }
        if code == 0x80 || code > 2 {
            self.ready = false;
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("MQTT SUBACK rejected: {code:#x}"),
            ));
        }
        self.ready = true;
        Ok(())
    }

    pub fn connected(&self) -> bool {
        self.connected && !self.retired
    }

    pub fn ready(&self) -> bool {
        self.ready && !self.retired
    }

    pub fn retire(&mut self) {
        self.connected = false;
        self.ready = false;
        self.retired = true;
        self.events.push("retired".into());
    }
}

/// Unkeyed topic for legacy/ephemeral route-only datagram tests (uses MioCube prefix).
pub fn topic(route: Route) -> String {
    format!("miocube/v1/{}/packet", hex::encode(route))
}

/// Keyed blinded topic for a custom datagram route.
pub fn blinded_route_topic(key: &SideChannelKey, route: Route) -> String {
    key.mqtt_route_topic(route)
}

pub fn address_for(service: Option<Service>, route: Route) -> CustomAddr {
    match service {
        Some(service) => {
            let mut bytes = [0u8; 32];
            bytes[..16].copy_from_slice(&service);
            bytes[16..].copy_from_slice(&route);
            CustomAddr::from_parts(TRANSPORT_ID, &bytes)
        }
        None => CustomAddr::from_parts(TRANSPORT_ID, &route),
    }
}

pub fn route_from_addr(addr: &CustomAddr, expected_service: Option<Service>) -> io::Result<Route> {
    if addr.id() != TRANSPORT_ID {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "wrong MQTT transport ID",
        ));
    }
    match expected_service {
        Some(service) if addr.data().len() == 32 && addr.data()[..16] == service => {
            let mut route = [0u8; 16];
            route.copy_from_slice(&addr.data()[16..]);
            Ok(route)
        }
        None if addr.data().len() == 16 => {
            let mut route = [0u8; 16];
            route.copy_from_slice(addr.data());
            Ok(route)
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "wrong MQTT route address",
        )),
    }
}

pub fn encode_datagram(source: Route, bytes: &[u8]) -> io::Result<Vec<u8>> {
    if bytes.is_empty() || bytes.len() > MAX_DATAGRAM {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid MQTT datagram size",
        ));
    }
    let mut out = Vec::with_capacity(DATAGRAM_MAGIC.len() + source.len() + bytes.len());
    out.extend_from_slice(DATAGRAM_MAGIC);
    out.extend_from_slice(&source);
    out.extend_from_slice(bytes);
    Ok(out)
}

pub fn decode_datagram(bytes: &[u8]) -> io::Result<(Route, Vec<u8>)> {
    let header_len = DATAGRAM_MAGIC.len() + 16;
    if bytes.len() <= header_len
        || bytes.len() > header_len + MAX_DATAGRAM
        || &bytes[..4] != DATAGRAM_MAGIC
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid MQTT datagram frame",
        ));
    }
    let mut source = [0u8; 16];
    source.copy_from_slice(&bytes[4..20]);
    Ok((source, bytes[20..].to_vec()))
}

// ---------------------------------------------------------------------------
// Zero-dependency MQTT 3.1.1 wire packet codec
// ---------------------------------------------------------------------------

/// Parameters for an MQTT 3.1.1 `CONNECT` packet.
#[derive(Clone, PartialEq, Eq)]
pub struct MqttConnectParams {
    pub client_id: String,
    pub keep_alive_secs: u16,
    pub clean_session: bool,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl std::fmt::Debug for MqttConnectParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MqttConnectParams")
            .field("client_id", &self.client_id)
            .field("keep_alive_secs", &self.keep_alive_secs)
            .field("clean_session", &self.clean_session)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

impl Drop for MqttConnectParams {
    fn drop(&mut self) {
        if let Some(pwd) = self.password.as_mut() {
            zeroize::Zeroize::zeroize(pwd);
        }
    }
}

impl MqttConnectParams {
    pub fn new(client_id: impl Into<String>, keep_alive_secs: u16) -> Self {
        Self {
            client_id: client_id.into(),
            keep_alive_secs,
            clean_session: true,
            username: None,
            password: None,
        }
    }
}

/// Wire-level MQTT 3.1.1 control packets supported by MioCube signaling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MqttPacket {
    Connect(MqttConnectParams),
    ConnAck {
        session_present: bool,
        return_code: u8,
    },
    Publish {
        dup: bool,
        qos: u8,
        retain: bool,
        topic: String,
        packet_id: Option<u16>,
        payload: Vec<u8>,
    },
    PubAck {
        packet_id: u16,
    },
    Subscribe {
        packet_id: u16,
        topics: Vec<(String, u8)>,
    },
    SubAck {
        packet_id: u16,
        return_codes: Vec<u8>,
    },
    Unsubscribe {
        packet_id: u16,
        topics: Vec<String>,
    },
    UnsubAck {
        packet_id: u16,
    },
    PingReq,
    PingResp,
    Disconnect,
}

fn push_mqtt_str(out: &mut Vec<u8>, value: &str) -> io::Result<()> {
    let len = u16::try_from(value.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "MQTT UTF-8 string exceeds u16 length",
        )
    })?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(value.as_bytes());
    Ok(())
}

fn read_mqtt_str<'a>(buf: &'a [u8], pos: &mut usize) -> io::Result<&'a str> {
    if buf.len().saturating_sub(*pos) < 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated MQTT string length",
        ));
    }
    let len = u16::from_be_bytes([buf[*pos], buf[*pos + 1]]) as usize;
    *pos += 2;
    if buf.len().saturating_sub(*pos) < len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated MQTT string body",
        ));
    }
    let value = std::str::from_utf8(&buf[*pos..*pos + len])
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid MQTT UTF-8 string"))?;
    *pos += len;
    Ok(value)
}

fn read_u16(buf: &[u8], pos: &mut usize) -> io::Result<u16> {
    if buf.len().saturating_sub(*pos) < 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated MQTT u16 field",
        ));
    }
    let val = u16::from_be_bytes([buf[*pos], buf[*pos + 1]]);
    *pos += 2;
    Ok(val)
}

fn frame_mqtt(fixed_header: u8, body: &[u8]) -> io::Result<Vec<u8>> {
    if body.len() > MAX_MQTT_PACKET {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "MQTT packet exceeds maximum wire size",
        ));
    }
    let mut out = Vec::with_capacity(5 + body.len());
    out.push(fixed_header);
    let mut remaining = body.len();
    loop {
        let mut byte = (remaining % 128) as u8;
        remaining /= 128;
        if remaining > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if remaining == 0 {
            break;
        }
    }
    out.extend_from_slice(body);
    Ok(out)
}

/// Encode an [`MqttPacket`] into MQTT 3.1.1 wire bytes.
pub fn encode_packet(packet: &MqttPacket) -> io::Result<Vec<u8>> {
    match packet {
        MqttPacket::Connect(params) => {
            if params.password.is_some() && params.username.is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "MQTT 3.1.1 password flag requires username",
                ));
            }
            let mut body = Vec::with_capacity(32 + params.client_id.len());
            push_mqtt_str(&mut body, "MQTT")?;
            body.push(4); // Protocol level 4 (MQTT 3.1.1)
            let mut flags = 0u8;
            if params.clean_session {
                flags |= 0x02;
            }
            if params.username.is_some() {
                flags |= 0x80;
            }
            if params.password.is_some() {
                flags |= 0x40;
            }
            body.push(flags);
            body.extend_from_slice(&params.keep_alive_secs.to_be_bytes());
            push_mqtt_str(&mut body, &params.client_id)?;
            if let Some(username) = &params.username {
                push_mqtt_str(&mut body, username)?;
            }
            if let Some(password) = &params.password {
                push_mqtt_str(&mut body, password)?;
            }
            frame_mqtt(0x10, &body)
        }
        MqttPacket::ConnAck {
            session_present,
            return_code,
        } => frame_mqtt(0x20, &[u8::from(*session_present), *return_code]),
        MqttPacket::Publish {
            dup,
            qos,
            retain,
            topic,
            packet_id,
            payload,
        } => {
            if *qos > 2 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid MQTT QoS level",
                ));
            }
            let header = 0x30
                | (if *dup { 0x08 } else { 0 })
                | ((*qos & 0x03) << 1)
                | u8::from(*retain);
            let mut body = Vec::with_capacity(4 + topic.len() + payload.len());
            push_mqtt_str(&mut body, topic)?;
            if *qos > 0 {
                let pid = packet_id.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "MQTT QoS > 0 PUBLISH requires packet_id",
                    )
                })?;
                body.extend_from_slice(&pid.to_be_bytes());
            }
            body.extend_from_slice(payload);
            frame_mqtt(header, &body)
        }
        MqttPacket::PubAck { packet_id } => frame_mqtt(0x40, &packet_id.to_be_bytes()),
        MqttPacket::Subscribe { packet_id, topics } => {
            if topics.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "MQTT SUBSCRIBE requires at least one topic",
                ));
            }
            let mut body = Vec::with_capacity(2 + topics.len() * 24);
            body.extend_from_slice(&packet_id.to_be_bytes());
            for (topic, qos) in topics {
                if *qos > 2 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid MQTT SUBSCRIBE QoS",
                    ));
                }
                push_mqtt_str(&mut body, topic)?;
                body.push(*qos);
            }
            frame_mqtt(0x82, &body)
        }
        MqttPacket::SubAck {
            packet_id,
            return_codes,
        } => {
            let mut body = Vec::with_capacity(2 + return_codes.len());
            body.extend_from_slice(&packet_id.to_be_bytes());
            body.extend_from_slice(return_codes);
            frame_mqtt(0x90, &body)
        }
        MqttPacket::Unsubscribe { packet_id, topics } => {
            if topics.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "MQTT UNSUBSCRIBE requires at least one topic",
                ));
            }
            let mut body = Vec::with_capacity(2 + topics.len() * 24);
            body.extend_from_slice(&packet_id.to_be_bytes());
            for topic in topics {
                push_mqtt_str(&mut body, topic)?;
            }
            frame_mqtt(0xa2, &body)
        }
        MqttPacket::UnsubAck { packet_id } => frame_mqtt(0xb0, &packet_id.to_be_bytes()),
        MqttPacket::PingReq => Ok(vec![0xc0, 0x00]),
        MqttPacket::PingResp => Ok(vec![0xd0, 0x00]),
        MqttPacket::Disconnect => Ok(vec![0xe0, 0x00]),
    }
}

/// Decode one MQTT 3.1.1 packet from a streaming byte buffer.
///
/// Returns `Ok(None)` when more bytes are needed, `Ok(Some((packet, consumed)))`
/// on a complete packet, or `Err(InvalidData)` on malformed/oversized input.
pub fn decode_packet(buf: &[u8]) -> io::Result<Option<(MqttPacket, usize)>> {
    if buf.len() < 2 {
        return Ok(None);
    }
    let header = buf[0];
    let mut multiplier = 1usize;
    let mut remaining = 0usize;
    let mut header_len = 1usize;
    loop {
        let Some(&byte) = buf.get(header_len) else {
            return Ok(None);
        };
        header_len += 1;
        remaining += usize::from(byte & 0x7f) * multiplier;
        if remaining > MAX_MQTT_PACKET {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MQTT packet exceeds maximum wire size",
            ));
        }
        if byte & 0x80 == 0 {
            break;
        }
        multiplier *= 128;
        if multiplier > 128 * 128 * 128 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "malformed MQTT remaining length varint",
            ));
        }
    }
    let total = header_len + remaining;
    if buf.len() < total {
        return Ok(None);
    }
    let body = &buf[header_len..total];
    let packet_type = header >> 4;
    let flags = header & 0x0f;
    let packet = match packet_type {
        1 => {
            let mut pos = 0;
            let proto = read_mqtt_str(body, &mut pos)?;
            if proto != "MQTT" && proto != "MQIsdp" {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unsupported MQTT protocol name",
                ));
            }
            if body.len().saturating_sub(pos) < 4 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated MQTT CONNECT variable header",
                ));
            }
            let _level = body[pos];
            let connect_flags = body[pos + 1];
            let keep_alive_secs = u16::from_be_bytes([body[pos + 2], body[pos + 3]]);
            pos += 4;
            let client_id = read_mqtt_str(body, &mut pos)?.to_owned();
            // Skip optional will topic + payload if will flag (0x04) is set.
            if connect_flags & 0x04 != 0 {
                let _will_topic = read_mqtt_str(body, &mut pos)?;
                let _will_msg = read_mqtt_str(body, &mut pos)?;
            }
            let username = if connect_flags & 0x80 != 0 {
                Some(read_mqtt_str(body, &mut pos)?.to_owned())
            } else {
                None
            };
            let password = if connect_flags & 0x40 != 0 {
                Some(read_mqtt_str(body, &mut pos)?.to_owned())
            } else {
                None
            };
            MqttPacket::Connect(MqttConnectParams {
                client_id,
                keep_alive_secs,
                clean_session: connect_flags & 0x02 != 0,
                username,
                password,
            })
        }
        2 => {
            if body.len() != 2 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid MQTT CONNACK length",
                ));
            }
            MqttPacket::ConnAck {
                session_present: body[0] & 0x01 != 0,
                return_code: body[1],
            }
        }
        3 => {
            let dup = flags & 0x08 != 0;
            let qos = (flags >> 1) & 0x03;
            let retain = flags & 0x01 != 0;
            if qos > 2 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid MQTT PUBLISH QoS",
                ));
            }
            let mut pos = 0;
            let topic = read_mqtt_str(body, &mut pos)?.to_owned();
            let packet_id = if qos > 0 {
                Some(read_u16(body, &mut pos)?)
            } else {
                None
            };
            MqttPacket::Publish {
                dup,
                qos,
                retain,
                topic,
                packet_id,
                payload: body[pos..].to_vec(),
            }
        }
        4 => {
            let mut pos = 0;
            let packet_id = read_u16(body, &mut pos)?;
            MqttPacket::PubAck { packet_id }
        }
        8 => {
            let mut pos = 0;
            let packet_id = read_u16(body, &mut pos)?;
            let mut topics = Vec::new();
            while pos < body.len() {
                let topic = read_mqtt_str(body, &mut pos)?.to_owned();
                if pos >= body.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "missing QoS byte in MQTT SUBSCRIBE",
                    ));
                }
                let qos = body[pos];
                pos += 1;
                topics.push((topic, qos));
            }
            MqttPacket::Subscribe { packet_id, topics }
        }
        9 => {
            let mut pos = 0;
            let packet_id = read_u16(body, &mut pos)?;
            MqttPacket::SubAck {
                packet_id,
                return_codes: body[pos..].to_vec(),
            }
        }
        10 => {
            let mut pos = 0;
            let packet_id = read_u16(body, &mut pos)?;
            let mut topics = Vec::new();
            while pos < body.len() {
                topics.push(read_mqtt_str(body, &mut pos)?.to_owned());
            }
            MqttPacket::Unsubscribe { packet_id, topics }
        }
        11 => {
            let mut pos = 0;
            let packet_id = read_u16(body, &mut pos)?;
            MqttPacket::UnsubAck { packet_id }
        }
        12 => MqttPacket::PingReq,
        13 => MqttPacket::PingResp,
        14 => MqttPacket::Disconnect,
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported MQTT packet type: {other}"),
            ));
        }
    };
    Ok(Some((packet, total)))
}

/// Convenience encoder for `CONNECT`.
pub fn encode_connect(params: &MqttConnectParams) -> io::Result<Vec<u8>> {
    encode_packet(&MqttPacket::Connect(params.clone()))
}

/// Convenience encoder for `SUBSCRIBE` (single topic, QoS 0).
pub fn encode_subscribe(packet_id: u16, topic: &str) -> io::Result<Vec<u8>> {
    encode_packet(&MqttPacket::Subscribe {
        packet_id,
        topics: vec![(topic.to_owned(), 0)],
    })
}

/// Convenience encoder for `UNSUBSCRIBE` (single topic).
pub fn encode_unsubscribe(packet_id: u16, topic: &str) -> io::Result<Vec<u8>> {
    encode_packet(&MqttPacket::Unsubscribe {
        packet_id,
        topics: vec![topic.to_owned()],
    })
}

/// Convenience encoder for QoS 0 `PUBLISH`.
pub fn encode_publish(topic: &str, payload: &[u8]) -> io::Result<Vec<u8>> {
    encode_packet(&MqttPacket::Publish {
        dup: false,
        qos: 0,
        retain: false,
        topic: topic.to_owned(),
        packet_id: None,
        payload: payload.to_vec(),
    })
}

/// Convenience encoder for `PINGREQ`.
pub fn encode_pingreq() -> Vec<u8> {
    vec![0xc0, 0x00]
}

/// Convenience encoder for `PINGRESP`.
pub fn encode_pingresp() -> Vec<u8> {
    vec![0xd0, 0x00]
}

/// Convenience encoder for `DISCONNECT`.
pub fn encode_disconnect() -> Vec<u8> {
    vec![0xe0, 0x00]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_address_roundtrip_and_isolation() {
        let service = [0x11; 16];
        let route = [0x42; 16];
        let addr = address_for(Some(service), route);
        assert_eq!(route_from_addr(&addr, Some(service)).unwrap(), route);
        assert!(route_from_addr(&addr, Some([0x22; 16])).is_err());
        assert!(route_from_addr(&addr, None).is_err());

        let foreign = CustomAddr::from_parts(TRANSPORT_ID + 1, &route);
        assert!(route_from_addr(&foreign, None).is_err());
    }

    #[test]
    fn datagram_frame_bounds_and_validation() {
        let route = [7u8; 16];
        let payload = vec![0xab; 128];
        let framed = encode_datagram(route, &payload).unwrap();
        let (decoded_route, decoded_payload) = decode_datagram(&framed).unwrap();
        assert_eq!(decoded_route, route);
        assert_eq!(decoded_payload, payload);

        assert!(encode_datagram(route, &[]).is_err());
        assert!(encode_datagram(route, &vec![1u8; MAX_DATAGRAM + 1]).is_err());
        assert!(decode_datagram(b"BAD1").is_err());
    }

    #[test]
    fn qualification_state_machine_order() {
        let mut q = Qualification::default();
        assert!(!q.ready());
        assert!(q.subscribe().is_err());
        assert!(q.suback(0).is_err());
        q.connack(0).unwrap();
        assert!(q.connected());
        assert!(!q.ready());
        q.subscribe().unwrap();
        q.suback(0).unwrap();
        assert!(q.ready());
        q.retire();
        assert!(!q.connected());
        assert!(!q.ready());
        assert!(q.subscribe().is_err());
    }

    #[test]
    fn mqtt_packet_codec_roundtrips_and_handles_partial_reads() {
        let packets = vec![
            MqttPacket::Connect(MqttConnectParams {
                client_id: "mc-test-1".into(),
                keep_alive_secs: 20,
                clean_session: true,
                username: Some("miocube".into()),
                password: Some("s3cr3t".into()),
            }),
            MqttPacket::ConnAck {
                session_present: false,
                return_code: 0,
            },
            MqttPacket::Subscribe {
                packet_id: 7,
                topics: vec![("mc/v2/deadbeef/c/01234567".into(), 0)],
            },
            MqttPacket::SubAck {
                packet_id: 7,
                return_codes: vec![0],
            },
            MqttPacket::Publish {
                dup: false,
                qos: 0,
                retain: false,
                topic: "mc/v2/deadbeef/c/01234567".into(),
                packet_id: None,
                payload: vec![0x5a; 300],
            },
            MqttPacket::PingReq,
            MqttPacket::PingResp,
            MqttPacket::Unsubscribe {
                packet_id: 8,
                topics: vec!["mc/v2/deadbeef/c/01234567".into()],
            },
            MqttPacket::UnsubAck { packet_id: 8 },
            MqttPacket::Disconnect,
        ];

        for expected in packets {
            let wire = encode_packet(&expected).unwrap();
            if wire.len() > 1 {
                assert!(decode_packet(&wire[..wire.len() - 1]).unwrap().is_none());
            }
            let (decoded, consumed) = decode_packet(&wire).unwrap().unwrap();
            assert_eq!(consumed, wire.len());
            assert_eq!(decoded, expected);
        }
    }

    #[test]
    fn blinded_topic_and_aead_hide_plaintext_and_reject_tamper() {
        let net_id = [0xaa; 32];
        let secret = [0x55; 32];
        let node = [0x33; 32];
        let key = SideChannelKey::derive(&net_id, &secret, 1);

        let topic = key.mqtt_contact_topic(Some(&node));
        assert!(topic.starts_with("mc/v2/"));
        assert!(!topic.contains(&hex::encode(net_id)));
        assert!(!topic.contains(&hex::encode(node)));

        let plaintext = b"node=3333 addr=198.51.100.42:51820";
        let mut sealed = key
            .seal_payload(b"miocube.mqtt.contact.v2", topic.as_bytes(), plaintext)
            .unwrap();
        assert!(!sealed.windows(12).any(|w| w == b"198.51.100.4"));

        let opened = key
            .open_payload(b"miocube.mqtt.contact.v2", topic.as_bytes(), &sealed)
            .unwrap();
        assert_eq!(opened, plaintext);

        // Wrong AAD fails authentication.
        assert!(
            key.open_payload(b"miocube.mqtt.contact.v2", b"wrong-topic", &sealed)
                .is_err()
        );
        // Tampered ciphertext fails authentication.
        let last = sealed.len() - 1;
        sealed[last] ^= 0xff;
        assert!(
            key.open_payload(b"miocube.mqtt.contact.v2", topic.as_bytes(), &sealed)
                .is_err()
        );
    }
}

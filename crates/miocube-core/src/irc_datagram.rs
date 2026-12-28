//! IRC RFC 1459 / IRCv3 wire codec, keyed blinded channel derivation,
//! `XChaCha20Poly1305` encrypted contact framing, and bounded datagram fragmentation.
//!
//! Pure protocol logic shared by native and browser WASM hosts.

use std::{
    collections::{HashMap, VecDeque},
    io,
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use iroh_base::CustomAddr;
use serde::{Deserialize, Serialize};

use crate::mqtt_datagram::SideChannelKey;

/// Custom transport identifier (`"mioirc"` in ASCII hex).
pub const TRANSPORT_ID: u64 = 0x6d696f697263;
/// Maximum datagram payload bytes.
pub const MAX_DATAGRAM: usize = 2048;
/// Default raw chunk bytes per IRC fragment.
pub const CHUNK: usize = 128;
/// RFC 1459 maximum line length including CRLF.
pub const IRC_LINE_LIMIT: usize = 512;
/// Bounded queue depth for signaling packets.
pub const QUEUE_DEPTH: usize = 64;

const MAX_PENDING_MESSAGES: usize = 32;
const MAX_RETIRED_MESSAGES: usize = 128;
const ENCRYPTED_CONTACT_PREFIX: &str = "MIE2";
const ENCRYPTED_CONTACT_PURPOSE: &[u8] = b"miocube.irc.contact.v2";

pub type Route = [u8; 16];
pub type Service = [u8; 16];

/// Pacing and reassembly timing profile for IRC signaling.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub pacing_ms: u64,
    pub assembly_ttl_ms: u64,
    pub queue_ttl_ms: u64,
    pub attempt_ms: u64,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            pacing_ms: 40,
            assembly_ttl_ms: 8_000,
            queue_ttl_ms: 4_000,
            attempt_ms: 15_000,
        }
    }
}

impl Profile {
    pub fn slow() -> Self {
        Self {
            pacing_ms: 1_200,
            assembly_ttl_ms: 25_000,
            queue_ttl_ms: 25_000,
            attempt_ms: 60_000,
        }
    }

    pub fn validate(&self) -> io::Result<()> {
        if self.pacing_ms == 0
            || self.assembly_ttl_ms == 0
            || self.queue_ttl_ms == 0
            || self.attempt_ms == 0
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid IRC profile",
            ));
        }
        Ok(())
    }
}

/// Descriptor for an IRC signaling server facility.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrcFacility {
    pub logical_id: String,
    pub native_url: String,
    pub wss_url: String,
    pub channel: String,
}

/// Derive a blinded IRC channel name (`"#mc<24-hex>"`) from a [`SideChannelKey`].
///
/// Contains zero plaintext `NetworkId`, `NodeId`, or `SocketAddr` material and
/// complies with RFC 1459 / IRCv3 channel length and character limits.
pub fn blinded_channel(key: &SideChannelKey) -> String {
    let tag = key.keyed_tag(b"miocube.irc.channel.v2", b"");
    format!("#mc{}", hex::encode(&tag[..12]))
}

/// Generate a short, identity-free IRC nickname (13 chars, safe for strict `NICKLEN`).
pub fn blinded_nick(entropy: [u8; 6]) -> String {
    format!("m{}", hex::encode(entropy))
}

// ---------------------------------------------------------------------------
// Zero-dependency IRC wire command encoders (with CRLF injection guard)
// ---------------------------------------------------------------------------

fn validate_irc_token(field: &str, value: &str, allow_space: bool) -> io::Result<()> {
    if value.is_empty()
        || value
            .bytes()
            .any(|b| b == b'\r' || b == b'\n' || b == 0 || (!allow_space && b == b' '))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid IRC {field}"),
        ));
    }
    Ok(())
}

fn check_line_limit(line: String) -> io::Result<String> {
    if line.len() > IRC_LINE_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IRC command exceeds 512-byte line limit",
        ));
    }
    Ok(line)
}

pub fn encode_cap_ls() -> String {
    "CAP LS 302\r\n".into()
}

pub fn encode_cap_req(caps: &[&str]) -> io::Result<String> {
    if caps.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "CAP REQ requires at least one capability",
        ));
    }
    for cap in caps {
        validate_irc_token("capability", cap, false)?;
    }
    check_line_limit(format!("CAP REQ :{}\r\n", caps.join(" ")))
}

pub fn encode_cap_end() -> String {
    "CAP END\r\n".into()
}

pub fn encode_pass(password: &str) -> io::Result<String> {
    validate_irc_token("PASS", password, false)?;
    check_line_limit(format!("PASS {password}\r\n"))
}

pub fn encode_nick(nick: &str) -> io::Result<String> {
    validate_irc_token("NICK", nick, false)?;
    check_line_limit(format!("NICK {nick}\r\n"))
}

pub fn encode_user(user: &str, realname: &str) -> io::Result<String> {
    validate_irc_token("USER", user, false)?;
    validate_irc_token("realname", realname, true)?;
    check_line_limit(format!("USER {user} 0 * :{realname}\r\n"))
}

pub fn encode_join(channel: &str) -> io::Result<String> {
    validate_irc_token("JOIN channel", channel, false)?;
    if !channel.starts_with('#') && !channel.starts_with('&') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IRC channel must start with '#' or '&'",
        ));
    }
    check_line_limit(format!("JOIN {channel}\r\n"))
}

pub fn encode_part(channel: &str, reason: &str) -> io::Result<String> {
    validate_irc_token("PART channel", channel, false)?;
    validate_irc_token("PART reason", reason, true)?;
    check_line_limit(format!("PART {channel} :{reason}\r\n"))
}

pub fn encode_privmsg(target: &str, text: &str) -> io::Result<String> {
    validate_irc_token("PRIVMSG target", target, false)?;
    validate_irc_token("PRIVMSG text", text, true)?;
    check_line_limit(format!("PRIVMSG {target} :{text}\r\n"))
}

pub fn encode_notice(target: &str, text: &str) -> io::Result<String> {
    validate_irc_token("NOTICE target", target, false)?;
    validate_irc_token("NOTICE text", text, true)?;
    check_line_limit(format!("NOTICE {target} :{text}\r\n"))
}

pub fn encode_ping(token: &str) -> io::Result<String> {
    validate_irc_token("PING token", token, false)?;
    check_line_limit(format!("PING :{token}\r\n"))
}

pub fn encode_pong(token: &str) -> io::Result<String> {
    validate_irc_token("PONG token", token, true)?;
    check_line_limit(format!("PONG :{token}\r\n"))
}

pub fn encode_quit(reason: &str) -> io::Result<String> {
    validate_irc_token("QUIT reason", reason, true)?;
    check_line_limit(format!("QUIT :{reason}\r\n"))
}

// ---------------------------------------------------------------------------
// Encrypted contact payload fragmentation over IRC PRIVMSG (MIE2)
// ---------------------------------------------------------------------------

/// Seal `plaintext` with `XChaCha20Poly1305` via [`SideChannelKey`] and split it
/// into IRC-safe `"MIE2 <msg_id> <idx>/<total> <b64url>"` fragment bodies.
///
/// The ciphertext is authenticated against `channel.as_bytes()` as AAD.
pub fn encode_encrypted_contact_fragments(
    key: &SideChannelKey,
    channel: &str,
    msg_id: [u8; 8],
    plaintext: &[u8],
    max_body_bytes: usize,
) -> io::Result<Vec<String>> {
    let sealed = key.seal_payload(ENCRYPTED_CONTACT_PURPOSE, channel.as_bytes(), plaintext)?;
    let encoded = URL_SAFE_NO_PAD.encode(&sealed);
    let msg_hex = hex::encode(msg_id);
    // Prefix: "MIE2 " (5) + 16 hex + " " (1) + "99/99 " (6) = 28 bytes worst-case.
    let header_reserve = ENCRYPTED_CONTACT_PREFIX.len() + 1 + msg_hex.len() + 1 + 6;
    if max_body_bytes <= header_reserve + 16 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IRC fragment capacity too small for encrypted contact header",
        ));
    }
    let chunk_chars = max_body_bytes - header_reserve;
    let total = encoded.len().div_ceil(chunk_chars);
    if total == 0 || total > 64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "encrypted contact exceeds IRC fragment limit",
        ));
    }
    let mut parts = Vec::with_capacity(total);
    for (idx, chunk) in encoded.as_bytes().chunks(chunk_chars).enumerate() {
        let chunk_str = std::str::from_utf8(chunk)
            .map_err(|_| io::Error::other("base64 chunk must be ASCII"))?;
        parts.push(format!(
            "{ENCRYPTED_CONTACT_PREFIX} {msg_hex} {}/{total} {chunk_str}",
            idx + 1
        ));
    }
    Ok(parts)
}

#[derive(Debug)]
struct PendingEncryptedContact {
    total: usize,
    created_ms: u64,
    parts: Vec<Option<String>>,
    received: usize,
}

/// Bounded reassembly and AEAD decryption buffer for `"MIE2"` encrypted IRC contacts.
#[derive(Debug)]
pub struct EncryptedContactReassembly {
    ttl_ms: u64,
    pending: HashMap<[u8; 8], PendingEncryptedContact>,
    retired: VecDeque<[u8; 8]>,
}

impl EncryptedContactReassembly {
    pub fn new(ttl_ms: u64) -> Self {
        Self {
            ttl_ms: ttl_ms.max(1_000),
            pending: HashMap::new(),
            retired: VecDeque::new(),
        }
    }

    pub fn expire(&mut self, now_ms: u64) {
        self.pending
            .retain(|_, entry| now_ms.saturating_sub(entry.created_ms) <= self.ttl_ms);
    }

    /// Feed an IRC `PRIVMSG` trailing body; returns `Some(plaintext)` once all
    /// fragments arrive and `XChaCha20Poly1305` authentication succeeds.
    pub fn receive(
        &mut self,
        key: &SideChannelKey,
        channel: &str,
        text: &str,
        now_ms: u64,
    ) -> Option<Vec<u8>> {
        self.expire(now_ms);
        let mut fields = text.split(' ');
        if fields.next() != Some(ENCRYPTED_CONTACT_PREFIX) {
            return None;
        }
        let msg_hex = fields.next()?;
        let progress = fields.next()?;
        let chunk = fields.next()?;
        if fields.next().is_some() || msg_hex.len() != 16 || chunk.is_empty() {
            return None;
        }
        let msg_bytes = hex::decode(msg_hex).ok()?;
        let msg_id: [u8; 8] = msg_bytes.try_into().ok()?;
        if self.retired.contains(&msg_id) {
            return None;
        }
        let (index_str, total_str) = progress.split_once('/')?;
        let index: usize = index_str.parse().ok()?;
        let total: usize = total_str.parse().ok()?;
        if index == 0 || total == 0 || index > total || total > 64 {
            return None;
        }

        if !self.pending.contains_key(&msg_id) && self.pending.len() >= MAX_PENDING_MESSAGES {
            if let Some((&oldest_id, _)) = self
                .pending
                .iter()
                .min_by_key(|(_, pending)| pending.created_ms)
            {
                self.pending.remove(&oldest_id);
            }
        }
        let entry = self
            .pending
            .entry(msg_id)
            .or_insert_with(|| PendingEncryptedContact {
                total,
                created_ms: now_ms,
                parts: vec![None; total],
                received: 0,
            });
        if entry.total != total {
            self.pending.remove(&msg_id);
            return None;
        }
        let slot = &mut entry.parts[index - 1];
        if let Some(existing) = slot {
            if existing != chunk {
                self.pending.remove(&msg_id);
            }
            return None;
        }
        *slot = Some(chunk.to_owned());
        entry.received += 1;
        if entry.received < entry.total {
            return None;
        }

        let completed = self.pending.remove(&msg_id)?;
        let mut joined = String::new();
        for part in completed.parts {
            joined.push_str(&part?);
        }
        let sealed = URL_SAFE_NO_PAD.decode(joined.as_bytes()).ok()?;
        let plaintext = key
            .open_payload(ENCRYPTED_CONTACT_PURPOSE, channel.as_bytes(), &sealed)
            .ok()?;

        self.retired.push_back(msg_id);
        while self.retired.len() > MAX_RETIRED_MESSAGES {
            self.retired.pop_front();
        }
        Some(plaintext)
    }
}

// ---------------------------------------------------------------------------
// Battle-tested IRC datagram transport codec (MIR2) & Qualification FSM
// ---------------------------------------------------------------------------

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
            "wrong IRC transport ID",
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
            "wrong IRC route address",
        )),
    }
}

/// Split an iroh custom datagram into `"MIR2"` IRC fragments.
pub fn fragments(target: Route, source: Route, id: [u8; 8], bytes: &[u8]) -> io::Result<Vec<String>> {
    fragments_with_capacity(target, source, id, bytes, IRC_LINE_LIMIT)
}

pub fn fragments_with_capacity(
    target: Route,
    source: Route,
    id: [u8; 8],
    bytes: &[u8],
    max_body_bytes: usize,
) -> io::Result<Vec<String>> {
    if bytes.is_empty() || bytes.len() > MAX_DATAGRAM {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid IRC datagram size",
        ));
    }
    let header_len = 5 + 32 + 1 + 32 + 1 + 16 + 1 + 6;
    if max_body_bytes <= header_len + 4 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IRC line capacity too small for MIR2 header",
        ));
    }
    let max_b64 = max_body_bytes - header_len;
    let raw_chunk = ((max_b64 / 4) * 3).clamp(1, CHUNK);
    let total = bytes.len().div_ceil(raw_chunk);
    let dst = hex::encode(target);
    let src = hex::encode(source);
    let msg = hex::encode(id);
    let mut out = Vec::with_capacity(total);
    for (idx, chunk) in bytes.chunks(raw_chunk).enumerate() {
        let encoded = URL_SAFE_NO_PAD.encode(chunk);
        out.push(format!(
            "MIR2 {dst} {src} {msg} {}/{total} {encoded}",
            idx + 1
        ));
    }
    Ok(out)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssemblySnapshot {
    pub pending: usize,
    pub completed: u64,
    pub expired: u64,
    pub duplicate_dropped: u64,
    pub rejected: u64,
}

#[derive(Debug)]
struct PendingMir2 {
    source: Route,
    total: usize,
    created_ms: u64,
    parts: Vec<Option<Vec<u8>>>,
    received: usize,
    total_bytes: usize,
}

#[derive(Debug)]
pub struct Reassembly {
    profile: Profile,
    pending: HashMap<(Route, [u8; 8]), PendingMir2>,
    retired: VecDeque<(Route, [u8; 8])>,
    snapshot: AssemblySnapshot,
}

impl Reassembly {
    pub fn new(profile: Profile) -> io::Result<Self> {
        profile.validate()?;
        Ok(Self {
            profile,
            pending: HashMap::new(),
            retired: VecDeque::new(),
            snapshot: AssemblySnapshot::default(),
        })
    }

    pub fn snapshot(&self) -> AssemblySnapshot {
        let mut snap = self.snapshot.clone();
        snap.pending = self.pending.len();
        snap
    }

    pub fn expire(&mut self, now_ms: u64) {
        let before = self.pending.len();
        let ttl = self.profile.assembly_ttl_ms;
        self.pending
            .retain(|_, entry| now_ms.saturating_sub(entry.created_ms) <= ttl);
        let dropped = before.saturating_sub(self.pending.len()) as u64;
        self.snapshot.expired += dropped;
    }

    pub fn receive(&mut self, text: &str, local_route: Route, now_ms: u64) -> Option<(Route, Vec<u8>)> {
        self.expire(now_ms);
        let mut fields = text.split(' ');
        if fields.next() != Some("MIR2") {
            return None;
        }
        let dst_hex = fields.next()?;
        let src_hex = fields.next()?;
        let id_hex = fields.next()?;
        let progress = fields.next()?;
        let payload_b64 = fields.next()?;
        if fields.next().is_some() {
            self.snapshot.rejected += 1;
            return None;
        }
        let Ok(dst_vec) = hex::decode(dst_hex) else {
            self.snapshot.rejected += 1;
            return None;
        };
        let Ok(dst): Result<Route, _> = dst_vec.try_into() else {
            self.snapshot.rejected += 1;
            return None;
        };
        if dst != local_route {
            return None;
        }
        let Ok(src_vec) = hex::decode(src_hex) else {
            self.snapshot.rejected += 1;
            return None;
        };
        let Ok(source): Result<Route, _> = src_vec.try_into() else {
            self.snapshot.rejected += 1;
            return None;
        };
        let Ok(id_vec) = hex::decode(id_hex) else {
            self.snapshot.rejected += 1;
            return None;
        };
        let Ok(msg_id): Result<[u8; 8], _> = id_vec.try_into() else {
            self.snapshot.rejected += 1;
            return None;
        };
        let key = (source, msg_id);
        if self.retired.contains(&key) {
            self.snapshot.duplicate_dropped += 1;
            return None;
        }
        let Some((idx_s, total_s)) = progress.split_once('/') else {
            self.snapshot.rejected += 1;
            return None;
        };
        let (Ok(index), Ok(total)) = (idx_s.parse::<usize>(), total_s.parse::<usize>()) else {
            self.snapshot.rejected += 1;
            return None;
        };
        if index == 0 || total == 0 || index > total || total > 64 {
            self.snapshot.rejected += 1;
            return None;
        }
        let Ok(chunk) = URL_SAFE_NO_PAD.decode(payload_b64.as_bytes()) else {
            self.snapshot.rejected += 1;
            return None;
        };
        if chunk.is_empty() || chunk.len() > MAX_DATAGRAM {
            self.snapshot.rejected += 1;
            return None;
        }
        if !self.pending.contains_key(&key) && self.pending.len() >= MAX_PENDING_MESSAGES {
            self.snapshot.rejected += 1;
            return None;
        }
        let entry = self.pending.entry(key).or_insert_with(|| PendingMir2 {
            source,
            total,
            created_ms: now_ms,
            parts: vec![None; total],
            received: 0,
            total_bytes: 0,
        });
        if entry.total != total {
            self.pending.remove(&key);
            self.snapshot.rejected += 1;
            return None;
        }
        let slot = &mut entry.parts[index - 1];
        if let Some(existing) = slot {
            if existing == &chunk {
                self.snapshot.duplicate_dropped += 1;
            } else {
                self.pending.remove(&key);
                self.snapshot.rejected += 1;
            }
            return None;
        }
        let new_total = entry.total_bytes.saturating_add(chunk.len());
        if new_total > MAX_DATAGRAM {
            self.pending.remove(&key);
            self.snapshot.rejected += 1;
            return None;
        }
        entry.total_bytes = new_total;
        *slot = Some(chunk);
        entry.received += 1;
        if entry.received < entry.total {
            return None;
        }
        let completed = self.pending.remove(&key)?;
        let mut out = Vec::with_capacity(completed.total_bytes);
        for part in completed.parts {
            out.extend_from_slice(&part?);
        }
        self.retired.push_back(key);
        while self.retired.len() > MAX_RETIRED_MESSAGES {
            self.retired.pop_front();
        }
        self.snapshot.completed += 1;
        Some((completed.source, out))
    }
}

/// Parsed IRC protocol line (IRCv3 tags stripped).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line<'a> {
    pub prefix: &'a str,
    pub command: &'a str,
    pub args: Vec<&'a str>,
    pub trailing: &'a str,
}

impl<'a> Line<'a> {
    pub fn prefix_nick(&self) -> &'a str {
        self.prefix
            .split_once('!')
            .map(|(nick, _)| nick)
            .unwrap_or(self.prefix)
    }
}

/// Parse one IRC line (with or without trailing CR/LF).
pub fn parse_line(raw: &str) -> io::Result<Line<'_>> {
    let mut rest = raw.trim_end_matches(['\r', '\n']);
    if rest.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "empty IRC line",
        ));
    }
    // Strip optional IRCv3 message tags (`@key=val;... `).
    if rest.starts_with('@') {
        let Some((_, after_tags)) = rest.split_once(' ') else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "malformed IRCv3 tags",
            ));
        };
        rest = after_tags.trim_start_matches(' ');
    }
    let prefix = if let Some(after_colon) = rest.strip_prefix(':') {
        let Some((p, remainder)) = after_colon.split_once(' ') else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "IRC line missing command after prefix",
            ));
        };
        rest = remainder.trim_start_matches(' ');
        p
    } else {
        ""
    };
    let (head, trailing) = if let Some((h, t)) = rest.split_once(" :") {
        (h, t)
    } else if let Some(t) = rest.strip_prefix(':') {
        ("", t)
    } else {
        (rest, "")
    };
    let mut parts = head.split_whitespace();
    let command = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing IRC command"))?;
    let args = parts.collect();
    Ok(Line {
        prefix,
        command,
        args,
        trailing,
    })
}

/// IRC registration, ISUPPORT, channel JOIN, and line-capacity qualification state machine.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Qualification {
    pub registered: bool,
    pub joined: bool,
    pub ready: bool,
    pub retired: bool,
    pub nicklen: Option<usize>,
    pub saferate_ms: Option<u64>,
    pub prefix_bytes: Option<usize>,
    pub events: Vec<String>,
}

const MAX_QUALIFICATION_EVENTS: usize = 64;

impl Qualification {
    fn push_event(&mut self, event: impl Into<String>) {
        if self.events.len() < MAX_QUALIFICATION_EVENTS {
            self.events.push(event.into());
        }
    }

    /// Feed a parsed IRC line and return any immediate protocol replies (`PONG`, `JOIN`).
    pub fn receive(&mut self, line: &Line<'_>, nick: &str, channel: &str) -> io::Result<Vec<String>> {
        if self.retired {
            return Ok(Vec::new());
        }
        let mut replies = Vec::new();
        match line.command {
            "PING" => {
                let token = if !line.trailing.is_empty() {
                    line.trailing
                } else {
                    line.args.first().copied().unwrap_or("keepalive")
                };
                replies.push(encode_pong(token)?);
            }
            "001" => {
                self.registered = true;
                self.push_event("001");
                replies.push(encode_join(channel)?);
            }
            "005" => {
                for token in &line.args {
                    if let Some(val) = token.strip_prefix("NICKLEN=")
                        && let Ok(n) = val.parse::<usize>()
                    {
                        self.nicklen = Some(n);
                    }
                    if let Some(val) = token.strip_prefix("SAFERATE=")
                        && let Ok(ms) = val.parse::<u64>()
                    {
                        self.saferate_ms = Some(ms);
                    }
                }
            }
            "JOIN" => {
                let joined_chan = if !line.trailing.is_empty() {
                    line.trailing
                } else {
                    line.args.first().copied().unwrap_or("")
                };
                if line.prefix_nick().eq_ignore_ascii_case(nick)
                    && joined_chan.eq_ignore_ascii_case(channel)
                {
                    self.joined = true;
                    if !line.prefix.is_empty() {
                        self.prefix_bytes = Some(line.prefix.len() + 2); // ":<prefix> "
                    }
                    self.push_event("join");
                }
            }
            "CHGHOST" => {
                if line.prefix_nick().eq_ignore_ascii_case(nick) && line.args.len() >= 2 {
                    let updated_len = nick.len() + 1 + line.args[0].len() + 1 + line.args[1].len() + 2;
                    self.prefix_bytes = Some(updated_len);
                }
            }
            "366" => {
                // End of /NAMES list -> channel is ready for transmission.
                let chan = line.args.get(1).copied().unwrap_or("");
                if self.registered && (chan.eq_ignore_ascii_case(channel) || self.joined) {
                    self.joined = true;
                    self.ready = true;
                    self.push_event("366");
                }
            }
            "KICK" => {
                let kicked_chan = line.args.first().copied().unwrap_or("");
                let kicked_nick = line.args.get(1).copied().unwrap_or("");
                if kicked_chan.eq_ignore_ascii_case(channel)
                    && kicked_nick.eq_ignore_ascii_case(nick)
                {
                    self.retire();
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        format!("kicked from IRC channel {channel}"),
                    ));
                }
            }
            "ERROR" => {
                self.retire();
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    format!("IRC server error: {}", line.trailing),
                ));
            }
            "404" | "433" | "471" | "473" | "474" | "475" | "477" => {
                self.retire();
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("IRC numeric rejection {}: {}", line.command, line.trailing),
                ));
            }
            _ => {}
        }
        Ok(replies)
    }

    pub fn fragment_interval_ms(&self, profile: &Profile) -> u64 {
        self.saferate_ms
            .map(|rate| rate.max(profile.pacing_ms))
            .unwrap_or(profile.pacing_ms)
    }

    /// Maximum safe PRIVMSG body length accounting for server-relayed `:nick!user@host ` prefix.
    pub fn fragment_capacity(&self, channel: &str) -> io::Result<usize> {
        let prefix = self.prefix_bytes.unwrap_or(64);
        let overhead = prefix + "PRIVMSG ".len() + channel.len() + " :".len() + "\r\n".len();
        if overhead >= IRC_LINE_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "IRC channel name leaves no PRIVMSG capacity",
            ));
        }
        Ok(IRC_LINE_LIMIT - overhead)
    }

    pub fn privmsg_line(&self, channel: &str, body: &str) -> io::Result<String> {
        let cap = self.fragment_capacity(channel)?;
        if body.len() > cap {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "IRC PRIVMSG body exceeds safe relayed line capacity",
            ));
        }
        encode_privmsg(channel, body)
    }

    pub fn retire(&mut self) {
        self.ready = false;
        self.joined = false;
        self.retired = true;
        self.push_event("retired");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn irc_command_encoders_and_injection_guard() {
        assert_eq!(encode_cap_ls(), "CAP LS 302\r\n");
        assert_eq!(encode_cap_end(), "CAP END\r\n");
        assert_eq!(
            encode_cap_req(&["message-tags", "echo-message"]).unwrap(),
            "CAP REQ :message-tags echo-message\r\n"
        );
        assert_eq!(encode_nick("m010203040506").unwrap(), "NICK m010203040506\r\n");
        assert_eq!(encode_join("#mc1234").unwrap(), "JOIN #mc1234\r\n");
        assert_eq!(
            encode_privmsg("#mc1234", "hello").unwrap(),
            "PRIVMSG #mc1234 :hello\r\n"
        );
        assert_eq!(
            encode_notice("#mc1234", "ping").unwrap(),
            "NOTICE #mc1234 :ping\r\n"
        );
        assert!(encode_privmsg("#mc1234", "bad\r\nQUIT :x").is_err());
        assert!(encode_join("nohash").is_err());
    }

    #[test]
    fn irc_qualification_and_encrypted_contact_roundtrip() {
        let net_id = [0x12; 32];
        let secret = [0x34; 32];
        let key = SideChannelKey::derive(&net_id, &secret, 2);
        let channel = blinded_channel(&key);
        assert!(channel.starts_with("#mc"));
        assert!(!channel.contains(&hex::encode(net_id)));

        let nick = blinded_nick([1, 2, 3, 4, 5, 6]);
        let mut q = Qualification::default();

        let ping = parse_line("PING :srv-tok").unwrap();
        assert_eq!(
            q.receive(&ping, &nick, &channel).unwrap(),
            vec!["PONG :srv-tok\r\n"]
        );

        let welcome_raw = format!(":irc.test 001 {nick} :Welcome");
        let welcome = parse_line(&welcome_raw).unwrap();
        assert_eq!(
            q.receive(&welcome, &nick, &channel).unwrap(),
            vec![format!("JOIN {channel}\r\n")]
        );
        let join_raw = format!(":{nick}!u@h JOIN :{channel}");
        let join = parse_line(&join_raw).unwrap();
        q.receive(&join, &nick, &channel).unwrap();
        let end_names_raw = format!(":irc.test 366 {nick} {channel} :End");
        let end_names = parse_line(&end_names_raw).unwrap();
        q.receive(&end_names, &nick, &channel).unwrap();
        assert!(q.ready);

        let cap = q.fragment_capacity(&channel).unwrap();
        let plaintext = b"{\"sender\":\"secret-node\",\"addrs\":[\"203.0.113.5:4433\"]}";
        let parts =
            encode_encrypted_contact_fragments(&key, &channel, [9u8; 8], plaintext, cap).unwrap();
        for part in &parts {
            assert!(!part.contains("203.0.113.5"));
            assert!(!part.contains("secret-node"));
            assert!(q.privmsg_line(&channel, part).is_ok());
        }

        let mut reassembly = EncryptedContactReassembly::new(8_000);
        let mut recovered = None;
        for part in &parts {
            if let Some(plain) = reassembly.receive(&key, &channel, part, 100) {
                recovered = Some(plain);
            }
        }
        assert_eq!(recovered.as_deref(), Some(plaintext.as_slice()));
    }

    #[test]
    fn mir2_datagram_fragments_and_reassembly() {
        let dst = [0x11; 16];
        let src = [0x22; 16];
        let payload: Vec<u8> = (0..512).map(|i| (i & 0xff) as u8).collect();
        let parts = fragments_with_capacity(dst, src, [5u8; 8], &payload, 300).unwrap();
        assert!(parts.len() > 2);

        let mut reassembly = Reassembly::new(Profile::default()).unwrap();
        let mut out = None;
        for part in &parts {
            if let Some(pkt) = reassembly.receive(part, dst, 10) {
                out = Some(pkt);
            }
        }
        assert_eq!(out, Some((src, payload)));
        // Duplicate retired fragment dropped.
        assert!(reassembly.receive(&parts[0], dst, 20).is_none());
        assert_eq!(reassembly.snapshot().duplicate_dropped, 1);
    }

    #[test]
    fn encrypted_contact_reassembly_evicts_oldest_when_full() {
        let key = SideChannelKey::derive(&[0xAB; 32], &[0xCD; 32], 1);
        let channel = blinded_channel(&key);
        let mut reassembly = EncryptedContactReassembly::new(60_000);

        for i in 0..MAX_PENDING_MESSAGES {
            let msg_id = (i as u64).to_be_bytes();
            let body = vec![b'x'; 260];
            let parts =
                encode_encrypted_contact_fragments(&key, &channel, msg_id, &body, 140).unwrap();
            assert!(parts.len() >= 2);
            assert!(
                reassembly
                    .receive(&key, &channel, &parts[0], 1_000 + i as u64)
                    .is_none()
            );
        }
        assert_eq!(reassembly.pending.len(), MAX_PENDING_MESSAGES);

        let fresh_id = [0xFF; 8];
        let fresh_plain = b"{\"sender\":\"fresh-peer\",\"addrs\":[\"198.51.100.7:4433\"]}";
        let fresh_parts =
            encode_encrypted_contact_fragments(&key, &channel, fresh_id, fresh_plain, 96).unwrap();
        assert!(fresh_parts.len() >= 2);
        let mut recovered = None;
        for (idx, part) in fresh_parts.iter().enumerate() {
            if let Some(plain) = reassembly.receive(&key, &channel, part, 5_000 + idx as u64) {
                recovered = Some(plain);
            }
        }
        assert_eq!(recovered.as_deref(), Some(fresh_plain.as_slice()));
        assert!(
            !reassembly.pending.contains_key(&0u64.to_be_bytes()),
            "oldest pending entry should have been evicted"
        );
    }
}

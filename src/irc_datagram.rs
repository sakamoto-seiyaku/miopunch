//! Shared MIR2 wire contract. Routes and logical facilities confer no identity.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use iroh_base::{CustomAddr, RelayUrl};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, io};

pub const TRANSPORT_ID: u64 = 0x6d696f697263;
pub const MAX_DATAGRAM: usize = 2048;
pub const CHUNK: usize = 128;
pub const IRC_LINE_LIMIT: usize = 512;
/// Fixed MIR2 fields and separators, before the Base64 fragment.
const FRAGMENT_HEADER: usize = 94;
const MAX_FRAGMENT: usize = (IRC_LINE_LIMIT - 2 - FRAGMENT_HEADER) / 4 * 3;
const MAX_PARTS: usize = MAX_DATAGRAM.div_ceil(CHUNK);
pub const QUEUE_DEPTH: usize = 64;
pub type Route = [u8; 16];
pub type Service = [u8; 16];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Profile {
    /// Fallback fragment interval for services without an active SAFERATE advertisement.
    pub pacing_ms: u64,
    pub assembly_ttl_ms: u64,
    pub queue_ttl_ms: u64,
    pub attempt_ms: u64,
}
impl Default for Profile {
    fn default() -> Self {
        Self {
            pacing_ms: 10,
            assembly_ttl_ms: 3000,
            queue_ttl_ms: 500,
            attempt_ms: 45000,
        }
    }
}
impl Profile {
    /// Owned slow-carrier experiment, never an implicit product deadline.
    pub fn slow() -> Self {
        Self {
            pacing_ms: 600,
            assembly_ttl_ms: 8000,
            queue_ttl_ms: 1500,
            attempt_ms: 30000,
        }
    }
    pub fn validate(&self) -> io::Result<()> {
        if !(1..=2000).contains(&self.pacing_ms)
            || !(100..=15000).contains(&self.assembly_ttl_ms)
            || !(1..=crate::connection_budget::MAX_MS).contains(&self.queue_ttl_ms)
            || !(100..=crate::connection_budget::MAX_MS).contains(&self.attempt_ms)
        {
            return Err(invalid("IRC profile exceeds bounded experiment limits"));
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct IrcFacility {
    pub logical_id: String,
    pub native_url: String,
    pub wss_url: String,
    pub channel: String,
}
impl IrcFacility {
    pub fn validate(&self) -> io::Result<()> {
        if self.logical_id.is_empty()
            || self.logical_id.len() > 128
            || self.logical_id.chars().any(char::is_control)
            || !self.channel.starts_with('#')
            || !(2..=64).contains(&self.channel.len())
            || !self
                .channel
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"#-_".contains(&b))
        {
            return Err(invalid("invalid IRC facility or channel namespace"));
        }
        let native = entry(&self.native_url)?;
        let wss = entry(&self.wss_url)?;
        if !matches!(native.scheme(), "irc" | "ircs")
            || native.path() != "/"
            || wss.scheme() != "wss"
        {
            return Err(invalid("IRC facility requires native IRC and WSS entries"));
        }
        Ok(())
    }
    pub fn service_tag(&self) -> io::Result<Service> {
        self.validate()?;
        let mut hash = Sha256::new();
        hash.update(b"miopunch/irc-facility/1\0");
        hash.update(self.logical_id.as_bytes());
        hash.update(b"\0");
        hash.update(self.channel.as_bytes());
        Ok(hash.finalize()[..16].try_into().unwrap())
    }
    pub fn check_allowed(&self, disabled: &[String]) -> io::Result<()> {
        self.validate()?;
        let native = origin(&self.native_url)?;
        let wss = origin(&self.wss_url)?;
        if disabled
            .iter()
            .any(|v| v == &self.logical_id || origin(v).is_ok_and(|v| v == native || v == wss))
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "IRC facility disabled",
            ));
        }
        Ok(())
    }
}
fn entry(value: &str) -> io::Result<RelayUrl> {
    let url: RelayUrl = value.parse().map_err(|_| invalid("invalid IRC entry"))?;
    if url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.port() == Some(0)
    {
        return Err(invalid("invalid IRC entry options"));
    }
    Ok(url)
}
fn origin(value: &str) -> io::Result<String> {
    let u = entry(value)?;
    let p = u.port().unwrap_or(match u.scheme() {
        "irc" => 6667,
        "ircs" => 6697,
        "wss" => 443,
        _ => return Err(invalid("invalid IRC entry scheme")),
    });
    Ok(format!(
        "{}://{}:{p}",
        u.scheme(),
        u.host_str()
            .unwrap()
            .trim_end_matches('.')
            .to_ascii_lowercase()
    ))
}
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
pub fn address(service: Service, route: Route) -> CustomAddr {
    let mut data = [0; 32];
    data[..16].copy_from_slice(&service);
    data[16..].copy_from_slice(&route);
    CustomAddr::from_parts(TRANSPORT_ID, &data)
}
pub fn route_from_addr(addr: &CustomAddr, service: Service) -> io::Result<Route> {
    if addr.id() != TRANSPORT_ID || addr.data().len() != 32 || addr.data()[..16] != service {
        return Err(invalid("IRC route belongs to another service"));
    }
    Ok(addr.data()[16..].try_into().unwrap())
}
pub fn fragments(target: Route, source: Route, id: u64, bytes: &[u8]) -> io::Result<Vec<String>> {
    fragments_with_capacity(target, source, id, bytes, CHUNK)
}
pub fn fragments_with_capacity(
    target: Route,
    source: Route,
    id: u64,
    bytes: &[u8],
    capacity: usize,
) -> io::Result<Vec<String>> {
    if bytes.is_empty() || bytes.len() > MAX_DATAGRAM {
        return Err(invalid("invalid IRC datagram size"));
    }
    if capacity == 0 || capacity > MAX_FRAGMENT || bytes.len().div_ceil(capacity) > MAX_PARTS {
        return Err(invalid("IRC fragment capacity exceeds bounded wire limits"));
    }
    let total = bytes.len().div_ceil(capacity);
    Ok(bytes
        .chunks(capacity)
        .enumerate()
        .map(|(index, chunk)| {
            format!(
                "MIR2 {} {} {id:016x} {index:02x} {total:02x} {}",
                hex::encode(target),
                hex::encode(source),
                STANDARD.encode(chunk)
            )
        })
        .collect())
}
struct Assembly {
    created: u64,
    parts: Vec<Option<Vec<u8>>>,
    fragment_size: Option<usize>,
    bytes: usize,
}
#[derive(Default, Clone, Debug, Serialize)]
pub struct AssemblyReport {
    pub pending: usize,
    pub pending_peak: usize,
    pub expired: u64,
    pub rejected: u64,
    pub delivered: u64,
    pub completed_age_ms: u64,
}
pub struct Reassembly {
    cancelled: bool,
    profile: Profile,
    pending: BTreeMap<(Route, u64), Assembly>,
    retired: BTreeMap<(Route, u64), u64>,
    report: AssemblyReport,
}
impl Reassembly {
    pub fn new(profile: Profile) -> io::Result<Self> {
        profile.validate()?;
        Ok(Self {
            cancelled: false,
            profile,
            pending: BTreeMap::new(),
            retired: BTreeMap::new(),
            report: AssemblyReport::default(),
        })
    }
    fn retire(&mut self, key: (Route, u64), now: u64) {
        if self.retired.len() >= 128 {
            if let Some(key) = self
                .retired
                .iter()
                .min_by_key(|(_, at)| *at)
                .map(|(key, _)| *key)
            {
                self.retired.remove(&key);
            }
        }
        self.retired.insert(key, now);
    }
    pub fn expire(&mut self, now: u64) {
        let expired: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, a)| now.saturating_sub(a.created) >= self.profile.assembly_ttl_ms)
            .map(|(key, _)| *key)
            .collect();
        for key in expired {
            self.pending.remove(&key);
            self.retire(key, now);
            self.report.expired += 1;
        }
        self.retired
            .retain(|_, at| now.saturating_sub(*at) < self.profile.assembly_ttl_ms);
        self.report.pending = self.pending.len();
    }
    pub fn snapshot(&self) -> AssemblyReport {
        self.report.clone()
    }
    pub fn cancel(&mut self) {
        self.cancelled = true;
        self.pending.clear();
        self.retired.clear();
        self.report.pending = 0;
    }
    pub fn receive(&mut self, text: &str, own: Route, now: u64) -> Option<(Route, Vec<u8>)> {
        if self.cancelled {
            return None;
        }
        self.expire(now);
        if text.len() > FRAGMENT_HEADER + MAX_FRAGMENT.div_ceil(3) * 4 {
            self.report.rejected += 1;
            return None;
        }
        let f: Vec<_> = text.split(' ').collect();
        if f.len() != 7 || f[0] != "MIR2" || f[1] != hex::encode(own) {
            return None;
        }
        let parsed = (|| {
            let source: Route = hex::decode(f[2]).ok()?.try_into().ok()?;
            if source == own || f[3].len() != 16 || f[4].len() != 2 || f[5].len() != 2 {
                return None;
            }
            let id = u64::from_str_radix(f[3], 16).ok()?;
            let i = usize::from_str_radix(f[4], 16).ok()?;
            let n = usize::from_str_radix(f[5], 16).ok()?;
            if n == 0
                || n > MAX_PARTS
                || i >= n
                || f[6].is_empty()
                || f[6].len() > MAX_FRAGMENT.div_ceil(3) * 4
            {
                return None;
            }
            let bytes = STANDARD.decode(f[6]).ok()?;
            if bytes.is_empty() || bytes.len() > MAX_FRAGMENT {
                return None;
            }
            Some((source, id, i, n, bytes))
        })();
        let Some((source, id, i, n, bytes)) = parsed else {
            self.report.rejected += 1;
            return None;
        };
        let key = (source, id);
        if self.retired.contains_key(&key) {
            return None;
        }
        if !self.pending.contains_key(&key) && self.pending.len() >= 32 {
            self.report.rejected += 1;
            return None;
        }
        let assembly = self.pending.entry(key).or_insert_with(|| Assembly {
            created: now,
            parts: vec![None; n],
            fragment_size: None,
            bytes: 0,
        });
        let new_part = assembly.parts.get(i).is_some_and(Option::is_none);
        let fragment_size = if i + 1 < n {
            Some(bytes.len())
        } else {
            assembly.fragment_size
        };
        let inconsistent_size = assembly
            .fragment_size
            .zip(fragment_size)
            .is_some_and(|(old, new)| old != new)
            || fragment_size.is_some_and(|size| {
                (i + 1 == n && bytes.len() > size)
                    || assembly
                        .parts
                        .last()
                        .and_then(Option::as_ref)
                        .is_some_and(|last| last.len() > size)
                    || size * (n - 1) + 1 > MAX_DATAGRAM
            });
        if assembly.parts.len() != n
            || assembly.parts[i].as_ref().is_some_and(|old| old != &bytes)
            || inconsistent_size
            || assembly.bytes + if new_part { bytes.len() } else { 0 } > MAX_DATAGRAM
        {
            self.pending.remove(&key);
            self.retire(key, now);
            self.report.rejected += 1;
            self.report.pending = self.pending.len();
            return None;
        }
        if new_part {
            assembly.bytes += bytes.len();
            assembly.parts[i] = Some(bytes);
        }
        assembly.fragment_size = fragment_size;
        self.report.pending = self.pending.len();
        self.report.pending_peak = self.report.pending_peak.max(self.report.pending);
        if !self.pending[&key].parts.iter().all(Option::is_some) {
            return None;
        }
        let assembly = self.pending.remove(&key).unwrap();
        let bytes: Vec<_> = assembly.parts.into_iter().flatten().flatten().collect();
        self.retire(key, now);
        self.report.pending = self.pending.len();
        self.report.delivered += 1;
        self.report.completed_age_ms = now.saturating_sub(assembly.created);
        Some((source, bytes))
    }
}

pub struct Line<'a> {
    pub prefix: &'a str,
    pub command: &'a str,
    pub args: Vec<&'a str>,
    pub trailing: &'a str,
}
pub fn parse_line(line: &str) -> io::Result<Line<'_>> {
    if line.len() + 2 > IRC_LINE_LIMIT || line.contains(['\r', '\n', '\0']) {
        return Err(invalid("invalid IRC line"));
    }
    let (prefix, body) = if let Some(rest) = line.strip_prefix(':') {
        rest.split_once(' ').ok_or(invalid("invalid IRC prefix"))?
    } else {
        ("", line)
    };
    let (head, trailing) = body.split_once(" :").unwrap_or((body, ""));
    let mut words = head.split_whitespace();
    let command = words.next().ok_or(invalid("empty IRC line"))?;
    Ok(Line {
        prefix,
        command,
        args: words.collect(),
        trailing,
    })
}
#[derive(Default, Clone, Debug, Serialize)]
pub struct Qualification {
    retired: bool,
    pub registered: bool,
    pub capability: bool,
    pub joined: bool,
    pub names_done: bool,
    pub ready: bool,
    pub safe_rate: bool,
    own_prefix_bytes: Option<usize>,
    pub isupport: Vec<String>,
}
impl Qualification {
    pub fn receive(
        &mut self,
        line: &Line<'_>,
        nick: &str,
        channel: &str,
    ) -> io::Result<Vec<String>> {
        if self.retired {
            return Ok(Vec::new());
        }
        let mut control = vec![];
        match line.command {
            "PING" => {
                let token = if line.trailing.is_empty() {
                    line.args.first().copied().unwrap_or("")
                } else {
                    line.trailing
                };
                control.push(format!("PONG :{token}\r\n"));
            }
            "001" if line.args.first() == Some(&nick) => {
                if !self.registered {
                    self.registered = true;
                    control.push(format!("JOIN {channel}\r\n"));
                }
            }
            "005" if line.args.first() == Some(&nick) => {
                self.capability = true;
                for arg in line.args.iter().skip(1) {
                    match *arg {
                        "SAFERATE" => self.safe_rate = true,
                        "-SAFERATE" => self.safe_rate = false,
                        value if value.starts_with("SAFERATE=") => self.safe_rate = false,
                        _ => {}
                    }
                    if let Some(v) = arg.strip_prefix("NICKLEN=") {
                        if v.parse::<usize>().unwrap_or(0) < nick.len() {
                            return Err(invalid("IRC nick limit"));
                        }
                    }
                    if self.isupport.len() < 128 {
                        self.isupport.push((*arg).into());
                    }
                }
            }
            "JOIN"
                if line.prefix.split('!').next() == Some(nick)
                    && (line.args.first() == Some(&channel) || line.trailing == channel) =>
            {
                let (_, user_host) = line
                    .prefix
                    .split_once('!')
                    .ok_or(invalid("missing IRC user prefix"))?;
                let (user, host) = user_host
                    .split_once('@')
                    .ok_or(invalid("missing IRC host prefix"))?;
                if user.is_empty() || host.is_empty() {
                    return Err(invalid("invalid IRC user prefix"));
                }
                self.own_prefix_bytes = Some(line.prefix.len());
                self.fragment_capacity(channel)?;
                self.joined = true
            }
            "CHGHOST" if line.prefix.split('!').next() == Some(nick) && line.args.len() == 2 => {
                self.own_prefix_bytes =
                    Some(nick.len() + line.args[0].len() + line.args[1].len() + 2);
                self.fragment_capacity(channel)?;
            }
            "366" if line.args.first() == Some(&nick) && line.args.get(1) == Some(&channel) => {
                self.names_done = true
            }
            "KICK" if line.args.first() == Some(&channel) && line.args.get(1) == Some(&nick) => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "IRC channel permission withdrawn",
                ));
            }
            "ERROR" | "403" | "404" | "405" | "407" | "421" | "433" | "439" | "471" | "473"
            | "474" | "475" | "477" | "479" => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("IRC service rejected: {}", line.command),
                ));
            }
            _ => {}
        }
        self.ready = self.registered && self.capability && self.joined && self.names_done;
        Ok(control)
    }
    /// A qualified service with SAFERATE handles rate limiting itself. Queue and
    /// socket bounds still apply; this never grants an unready or retired route.
    pub fn fragment_interval_ms(&self, profile: &Profile) -> u64 {
        if self.ready && self.safe_rate {
            0
        } else {
            profile.pacing_ms
        }
    }
    /// Budget the forwarded PRIVMSG, including `:nick!user@host ` and CRLF.
    pub fn fragment_capacity(&self, channel: &str) -> io::Result<usize> {
        let prefix = self
            .own_prefix_bytes
            .ok_or(invalid("IRC user prefix not qualified"))?;
        let remaining = IRC_LINE_LIMIT
            .checked_sub(prefix + channel.len() + 14 + FRAGMENT_HEADER)
            .ok_or(invalid("IRC prefix leaves no datagram capacity"))?;
        let capacity = remaining / 4 * 3;
        // Retain the existing sixteen-part and 2048-byte datagram bounds.
        if capacity < MAX_DATAGRAM.div_ceil(MAX_PARTS) {
            return Err(invalid("IRC prefix cannot carry bounded QUIC datagrams"));
        }
        Ok(capacity)
    }
    pub fn privmsg_line(&self, channel: &str, part: &str) -> io::Result<String> {
        if !self.ready || self.retired {
            return Err(invalid("IRC route not qualified"));
        }
        let prefix = self
            .own_prefix_bytes
            .ok_or(invalid("IRC user prefix not qualified"))?;
        let line = format!("PRIVMSG {channel} :{part}\r\n");
        if prefix + 2 + line.len() > IRC_LINE_LIMIT {
            return Err(invalid("IRC forwarded fragment exceeds line limit"));
        }
        Ok(line)
    }
    pub fn retire(&mut self) {
        self.retired = true;
        self.ready = false;
        self.safe_rate = false;
        self.own_prefix_bytes = None;
    }
}

#[cfg(test)]
mod datagram_contract_tests {
    use crate::irc_datagram::{
        Profile, Reassembly, fragments, fragments_with_capacity,
    };

    #[test]
    fn base64_uses_the_forwarded_line_budget_and_round_trips_every_byte_out_of_order() {
        use crate::irc_datagram::{Qualification, parse_line};
        let nick = "mio0123456789abcdef";
        let prefix = format!("{nick}!~u@abcdefghijklmnopq");
        let channel = "#mio-current-0123456789ab";
        assert_eq!((prefix.len(), channel.len()), (40, 25));
        let mut q = Qualification::default();
        assert!(q.fragment_capacity(channel).is_err());
        for raw in [
            format!(":server 001 {nick} :welcome"),
            format!(":server 005 {nick} SAFERATE :supported"),
            format!(":{prefix} JOIN :{channel}"),
            format!(":server 366 {nick} {channel} :names done"),
        ] {
            q.receive(&parse_line(&raw).unwrap(), nick, channel)
                .unwrap();
        }
        let capacity = q.fragment_capacity(channel).unwrap();
        assert_eq!(capacity, 252);
        assert_eq!(
            fragments_with_capacity([1; 16], [2; 16], 8, &[90; 1200], capacity)
                .unwrap()
                .len(),
            5
        );
        let bytes: Vec<_> = (0..2048).map(|i| (i % 256) as u8).collect();
        let parts = fragments_with_capacity([1; 16], [2; 16], 9, &bytes, capacity).unwrap();
        assert_eq!(parts.len(), 9);
        let mut assembly = Reassembly::new(Profile::default()).unwrap();
        let mut received = None;
        for (i, part) in parts.iter().rev().enumerate() {
            let sent = q.privmsg_line(channel, part).unwrap();
            let forwarded = format!(":{prefix} {sent}");
            assert!(forwarded.len() <= 512);
            let parsed = parse_line(forwarded.trim_end_matches("\r\n")).unwrap();
            received = assembly.receive(parsed.trailing, [1; 16], i as u64);
            if i < parts.len() - 1 {
                assert!(received.is_none());
            }
        }
        assert_eq!(received.unwrap().1, bytes);
        assert_eq!(assembly.snapshot().pending, 0);
        assert!(
            q.privmsg_line(
                channel,
                &fragments_with_capacity([1; 16], [2; 16], 1, &[0; 255], 255).unwrap()[0]
            )
            .is_err()
        );
        q.receive(
            &parse_line(&format!(
                ":{prefix} CHGHOST ~u abcdefghijklmnopqrstuvwxyz0123456789"
            ))
            .unwrap(),
            nick,
            channel,
        )
        .unwrap();
        assert!(q.fragment_capacity(channel).unwrap() < capacity);
        assert!(q.privmsg_line(channel, &parts[0]).is_err());
        q.retire();
        assert!(q.fragment_capacity(channel).is_err());
        assert!(q.privmsg_line(channel, &parts[0]).is_err());
    }

    fn replace_fragment_body(part: &str, bytes: &[u8]) -> String {
        let replacement = fragments_with_capacity([1; 16], [2; 16], 1, bytes, bytes.len()).unwrap();
        let (head, _) = part.rsplit_once(' ').unwrap();
        format!("{head} {}", replacement[0].rsplit_once(' ').unwrap().1)
    }

    #[test]
    fn base64_reassembly_rejects_inconsistent_sizes_and_datagrams_over_2048_bytes() {
        let parts = fragments_with_capacity([1; 16], [2; 16], 1, &[90; 2048], 252).unwrap();
        for bad in [
            replace_fragment_body(&parts[1], &[90; 240]),
            replace_fragment_body(parts.last().unwrap(), &[90; 40]),
        ] {
            let mut q = Reassembly::new(Profile::default()).unwrap();
            assert!(q.receive(&parts[0], [1; 16], 0).is_none());
            assert!(q.receive(&bad, [1; 16], 1).is_none());
            for part in &parts {
                assert!(q.receive(part, [1; 16], 2).is_none());
            }
            assert_eq!(q.snapshot().rejected, 1);
            assert_eq!(q.snapshot().pending, 0);
        }
        let small = fragments([1; 16], [2; 16], 1, &[0; 384]).unwrap();
        let mut q = Reassembly::new(Profile::default()).unwrap();
        let last = replace_fragment_body(&small[2], &[0; 129]);
        assert!(q.receive(&last, [1; 16], 0).is_none());
        assert!(q.receive(&small[0], [1; 16], 1).is_none());
        assert_eq!(q.snapshot().rejected, 1);
        assert_eq!(q.snapshot().pending, 0);
    }

    #[test]
    fn base64_malformed_padding_duplicate_and_fragment_count_limits_remain_bounded() {
        let parts = fragments_with_capacity([1; 16], [2; 16], 1, &[90; 1200], 252).unwrap();
        let short = fragments([1; 16], [2; 16], 2, &[90; 1]).unwrap();
        for bad in [
            short[0].trim_end_matches('=').to_string(),
            format!("{}$", short[0]),
            short[0].replace("Wg==", "Wh=="),
        ] {
            let mut q = Reassembly::new(Profile::default()).unwrap();
            assert!(q.receive(&bad, [1; 16], 0).is_none());
            assert_eq!(q.snapshot().rejected, 1);
            assert_eq!(q.snapshot().pending, 0);
        }
        let mut q = Reassembly::new(Profile::default()).unwrap();
        q.receive(&parts[0], [1; 16], 0);
        q.receive(&parts[0], [1; 16], 2999);
        q.expire(3000);
        assert_eq!(q.snapshot().expired, 1);
        assert!(q.receive(&parts[1], [1; 16], 3001).is_none());
        assert!(fragments_with_capacity([1; 16], [2; 16], 1, &[0; 2048], 127).is_err());
        assert!(fragments_with_capacity([1; 16], [2; 16], 1, &[0; 2049], 252).is_err());
        assert!(fragments_with_capacity([1; 16], [2; 16], 1, &[0; 1], 0).is_err());
    }

    #[tokio::test]
    async fn native_saferate_sends_a_complete_datagram_without_the_fallback_wait() {
        native_saferate_fragment_burst(false).await;
    }

    #[tokio::test]
    async fn native_late_saferate_wakes_a_pending_fallback_fragment_wait() {
        native_saferate_fragment_burst(true).await;
    }

    async fn native_saferate_fragment_burst(advertise_after_first: bool) {
        use crate::{
            irc_datagram::{IrcFacility, address},
            irc_transport::IrcTransport,
        };
        use std::time::Duration;
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = listener.local_addr().unwrap();
        let channel = "#owned-saferate";
        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (read, mut write) = socket.into_split();
            let mut lines = BufReader::new(read).lines();
            let nick = lines.next_line().await.unwrap().unwrap()[5..].to_string();
            assert!(
                lines
                    .next_line()
                    .await
                    .unwrap()
                    .unwrap()
                    .starts_with("USER ")
            );
            let token = if advertise_after_first {
                ""
            } else {
                "SAFERATE"
            };
            write.write_all(format!(":fixture 001 {nick} :welcome\r\n:fixture 005 {nick} NICKLEN=32 {token} :supported\r\n").as_bytes()).await.unwrap();
            assert_eq!(
                lines.next_line().await.unwrap().unwrap(),
                format!("JOIN {channel}")
            );
            write.write_all(format!(":{nick}!~u@localhost JOIN :{channel}\r\n:fixture 366 {nick} {channel} :names complete\r\n").as_bytes()).await.unwrap();
            let first = lines.next_line().await.unwrap().unwrap();
            if advertise_after_first {
                write
                    .write_all(format!(":fixture 005 {nick} SAFERATE :updated\r\n").as_bytes())
                    .await
                    .unwrap();
            }
            tokio::time::timeout(Duration::from_millis(400), async {
                let mut assembly = Reassembly::new(Profile::slow()).unwrap();
                let prefix = format!("PRIVMSG {channel} :");
                assert!(
                    assembly
                        .receive(first.strip_prefix(&prefix).unwrap(), [2; 16], 0)
                        .is_none()
                );
                for _ in 1..10 {
                    let line = lines.next_line().await.unwrap().unwrap();
                    let body = line.strip_prefix(&format!("PRIVMSG {channel} :")).unwrap();
                    if let Some((_, bytes)) = assembly.receive(body, [2; 16], 0) {
                        return bytes;
                    }
                }
                panic!("bounded Base64 fragments must deliver the complete 1200-byte datagram");
            })
            .await
        });
        let facility = IrcFacility {
            logical_id: "owned-native-saferate".into(),
            native_url: format!("irc://{server}/"),
            wss_url: "wss://localhost:1/webirc".into(),
            channel: channel.into(),
        };
        let transport = IrcTransport::from_facility(&facility, &[], Profile::slow(), None).unwrap();
        let datagrams = transport.bind_datagrams().unwrap();
        transport.wait_ready().await.unwrap();
        datagrams
            .send(
                &address(facility.service_tag().unwrap(), [2; 16]),
                &[90; 1200],
            )
            .await
            .unwrap();
        let delivered = peer.await.unwrap();
        transport.close();
        tokio::time::timeout(Duration::from_secs(2), async {
            while transport.traffic().snapshot()["driver_active"] != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            delivered.expect("SAFERATE must remove the configured 600 ms fragment wait"),
            vec![90; 1200]
        );
        assert!(datagrams.local_addresses().is_empty());
    }

    #[test]
    fn saferate_requires_own_valid_isupport_and_reverts_on_withdrawal_or_retirement() {
        use crate::irc_datagram::{Qualification, parse_line};
        let profile = Profile::slow();
        let mut q = Qualification::default();
        for raw in [
            ":server 001 mio :welcome",
            ":server 005 mio NICKLEN=32 :supported",
            ":mio!~u@host JOIN :#owned",
            ":server 366 mio #owned :names complete",
        ] {
            q.receive(&parse_line(raw).unwrap(), "mio", "#owned")
                .unwrap();
        }
        assert!(q.ready);
        assert_eq!(q.fragment_interval_ms(&profile), 600);
        for raw in [
            ":server 005 other SAFERATE :supported",
            ":server 005 mio SAFERATE=1 :supported",
            ":server 005 mio NOTSAFERATE :SAFERATE",
        ] {
            q.receive(&parse_line(raw).unwrap(), "mio", "#owned")
                .unwrap();
            assert_eq!(q.fragment_interval_ms(&profile), 600);
        }
        q.receive(
            &parse_line(":server 005 mio SAFERATE :supported").unwrap(),
            "mio",
            "#owned",
        )
        .unwrap();
        assert_eq!(q.fragment_interval_ms(&profile), 0);
        q.receive(
            &parse_line(":server 005 mio NICKLEN=32 :another ISUPPORT line").unwrap(),
            "mio",
            "#owned",
        )
        .unwrap();
        assert_eq!(q.fragment_interval_ms(&profile), 0);
        q.receive(
            &parse_line(":server 005 mio -SAFERATE :withdrawn").unwrap(),
            "mio",
            "#owned",
        )
        .unwrap();
        assert_eq!(q.fragment_interval_ms(&profile), 600);
        q.receive(
            &parse_line(":server 005 mio SAFERATE :supported").unwrap(),
            "mio",
            "#owned",
        )
        .unwrap();
        assert_eq!(q.fragment_interval_ms(&profile), 0);
        q.retire();
        q.receive(
            &parse_line(":server 005 mio SAFERATE :late event").unwrap(),
            "mio",
            "#owned",
        )
        .unwrap();
        assert!(!q.ready);
        assert_eq!(q.fragment_interval_ms(&profile), 600);
    }

    #[test]
    fn slow_fragments_deliver_only_a_complete_datagram_before_the_declared_deadline() {
        let own = [1; 16];
        let source = [2; 16];
        let bytes = vec![0x5a; 1200];
        let parts = fragments(own, source, 42, &bytes).unwrap();
        let mut assembly = Reassembly::new(Profile::slow()).unwrap();
        for (index, part) in parts.iter().enumerate() {
            let packet = assembly.receive(part, own, index as u64 * 600);
            if index < 9 {
                assert!(packet.is_none());
            } else {
                assert_eq!(packet.unwrap().1, bytes);
            }
        }
        assert_eq!(assembly.snapshot().pending, 0);
    }

    #[test]
    fn cancellation_retires_the_assembly_generation_even_when_all_fragments_arrive_later() {
        let parts = fragments([1; 16], [2; 16], 42, &[0x5a; 1200]).unwrap();
        let mut assembly = Reassembly::new(Profile::slow()).unwrap();
        assembly.receive(&parts[0], [1; 16], 0);
        assembly.cancel();
        for part in &parts {
            assert!(assembly.receive(part, [1; 16], 1).is_none());
        }
        assert_eq!(assembly.snapshot().pending, 0);
    }

    #[tokio::test]
    async fn native_ping_overtakes_a_slow_fragment_queue_and_cancel_retires_the_driver() {
        use crate::{
            irc_datagram::{IrcFacility, address},
            irc_transport::IrcTransport,
        };
        use std::time::Duration;
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = listener.local_addr().unwrap();
        let channel = "#owned-ping";
        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (read, mut write) = socket.into_split();
            let mut lines = BufReader::new(read).lines();
            let nick = lines
                .next_line()
                .await
                .unwrap()
                .unwrap()
                .strip_prefix("NICK ")
                .unwrap()
                .to_string();
            assert!(
                lines
                    .next_line()
                    .await
                    .unwrap()
                    .unwrap()
                    .starts_with("USER ")
            );
            write
                .write_all(
                    format!(
                        ":fixture 001 {nick} :welcome\r\n:fixture 005 {nick} NICKLEN=32 :supported\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            assert_eq!(
                lines.next_line().await.unwrap().unwrap(),
                format!("JOIN {channel}")
            );
            write.write_all(format!(":{nick}!~u@localhost JOIN :{channel}\r\n:fixture 366 {nick} {channel} :names done\r\n").as_bytes()).await.unwrap();
            assert!(
                lines
                    .next_line()
                    .await
                    .unwrap()
                    .unwrap()
                    .starts_with("PRIVMSG ")
            );
            let at = tokio::time::Instant::now();
            write
                .write_all(b"PING :owned-pacing-check\r\n")
                .await
                .unwrap();
            let pong = tokio::time::timeout(Duration::from_millis(500), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(pong, "PONG :owned-pacing-check");
            assert!(at.elapsed() < Duration::from_millis(500));
            while let Some(line) = lines.next_line().await.unwrap() {
                if line.starts_with("QUIT ") {
                    return;
                }
            }
            panic!("native cancellation must send owned-channel PART and QUIT");
        });
        let facility = IrcFacility {
            logical_id: "owned-native-ping".into(),
            native_url: format!("irc://{server}/"),
            wss_url: "wss://localhost:1/webirc".into(),
            channel: channel.into(),
        };
        let transport = IrcTransport::from_facility(&facility, &[], Profile::slow(), None).unwrap();
        let datagrams = transport.bind_datagrams().unwrap();
        transport.wait_ready().await.unwrap();
        datagrams
            .send(
                &address(facility.service_tag().unwrap(), [2; 16]),
                &[90; 1200],
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while transport.traffic().snapshot()["protocol"]["pong_sent"] != 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        transport.close();
        assert!(datagrams.local_addresses().is_empty());
        assert!(transport.wait_ready().await.is_err());
        assert!(
            datagrams
                .send(
                    &address(facility.service_tag().unwrap(), [2; 16]),
                    &[90; 1200]
                )
                .await
                .is_err()
        );

        tokio::time::timeout(Duration::from_secs(2), peer)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while transport.traffic().snapshot()["driver_active"] != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(transport.traffic().pending_assemblies(), 0);
        assert_eq!(
            transport.traffic().snapshot()["protocol"]["queue_pending"],
            0
        );
        assert_eq!(transport.traffic().sent_packets(), 0);
    }

    #[test]
    fn missing_and_conflicting_fragments_never_deliver_and_pending_stays_bounded() {
        let own = [1; 16];
        let source = [2; 16];
        let parts = fragments(own, source, 1, &[90; 1200]).unwrap();
        let mut missing = Reassembly::new(Profile::slow()).unwrap();
        for part in parts.iter().skip(1) {
            assert!(missing.receive(part, own, 0).is_none());
        }
        missing.expire(8000);
        assert_eq!(missing.snapshot().expired, 1);
        assert_eq!(missing.snapshot().pending, 0);
        for part in &parts {
            assert!(missing.receive(part, own, 8001).is_none());
        }
        let mut conflict = Reassembly::new(Profile::slow()).unwrap();
        conflict.receive(&parts[0], own, 0);
        let changed = fragments(own, source, 1, &[91; 1200]).unwrap().remove(0);
        conflict.receive(&changed, own, 1);
        for part in &parts {
            assert!(conflict.receive(part, own, 2).is_none());
        }
        assert_eq!(conflict.snapshot().rejected, 1);
        assert_eq!(conflict.snapshot().pending, 0);
        let mut bounded = Reassembly::new(Profile::slow()).unwrap();
        for id in 0..40 {
            let parts = fragments(own, source, id, &[90; 1200]).unwrap();
            assert!(bounded.receive(&parts[0], own, 0).is_none());
        }
        assert_eq!(bounded.snapshot().pending, 32);
        assert_eq!(bounded.snapshot().pending_peak, 32);
        assert_eq!(bounded.snapshot().rejected, 8);
        bounded.expire(8000);
        assert_eq!(bounded.snapshot().pending, 0);
        assert_eq!(bounded.snapshot().expired, 32);
    }

    #[test]
    fn default_three_second_profile_does_not_claim_qualification_for_the_slow_datagram() {
        let parts = fragments([1; 16], [2; 16], 1, &[90; 1200]).unwrap();
        let mut assembly = Reassembly::new(Profile::default()).unwrap();
        for (i, part) in parts.iter().enumerate() {
            assert!(assembly.receive(part, [1; 16], i as u64 * 600).is_none());
        }
        assert_eq!(assembly.snapshot().delivered, 0);
        assert_eq!(assembly.snapshot().expired, 1);
        assert_eq!(assembly.snapshot().pending, 0);
    }

    #[test]
    fn facility_entry_aliases_and_channel_names_do_not_bypass_disable_or_service_tags() {
        use crate::irc_datagram::{IrcFacility, address, route_from_addr};
        let facility = IrcFacility {
            logical_id: "owned".into(),
            native_url: "ircs://localhost:6697/".into(),
            wss_url: "wss://localhost:8097/webirc".into(),
            channel: "#owned".into(),
        };
        for disabled in [
            &facility.logical_id,
            &facility.native_url,
            &facility.wss_url,
        ] {
            assert!(facility.check_allowed(&[disabled.clone()]).is_err());
        }
        assert!(
            facility
                .check_allowed(&["wss://LOCALHOST:8097/other-entry".into()])
                .is_err()
        );
        assert!(
            facility
                .check_allowed(&["IRCS://LOCALHOST:6697/other-entry".into()])
                .is_err()
        );
        let mut other = facility.clone();
        other.channel = "#other".into();
        assert_ne!(
            facility.service_tag().unwrap(),
            other.service_tag().unwrap()
        );
        let target = address(facility.service_tag().unwrap(), [1; 16]);
        assert!(route_from_addr(&target, other.service_tag().unwrap()).is_err());
        other.channel = "#owned\r\nJOIN #human".into();
        assert!(other.validate().is_err());
    }

    #[test]
    fn readiness_requires_registration_isupport_own_join_and_matching_names_completion() {
        use crate::irc_datagram::{Qualification, parse_line};
        let mut q = Qualification::default();
        for line in [
            ":server 001 mio :welcome",
            ":server 366 mio #owned :names complete",
            ":mio!~u@host JOIN :#owned",
        ] {
            q.receive(&parse_line(line).unwrap(), "mio", "#owned")
                .unwrap();
            assert!(!q.ready);
        }
        q.receive(
            &parse_line(":server 005 mio NICKLEN=32 :supported").unwrap(),
            "mio",
            "#owned",
        )
        .unwrap();
        assert!(q.ready);
        q.retire();
        assert!(!q.ready);
        q.receive(
            &parse_line(":server 005 mio NICKLEN=32 :late event").unwrap(),
            "mio",
            "#owned",
        )
        .unwrap();
        assert!(!q.ready);
    }

    #[tokio::test]
    async fn native_whole_attempt_deadline_closes_a_silent_registration_and_clears_pending() {
        use crate::{irc_datagram::IrcFacility, irc_transport::IrcTransport};
        use std::time::Duration;
        use tokio::{io::AsyncReadExt, net::TcpListener};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            socket.read_to_end(&mut bytes).await.unwrap();
            assert!(!bytes.is_empty());
        });
        let facility = IrcFacility {
            logical_id: "owned-deadline".into(),
            native_url: format!("irc://{server}/"),
            wss_url: "wss://localhost:1/webirc".into(),
            channel: "#owned".into(),
        };
        let mut profile = Profile::slow();
        profile.attempt_ms = 200;
        let transport = IrcTransport::from_facility(&facility, &[], profile, None).unwrap();
        let mut datagrams = transport.bind_datagrams().unwrap();
        assert!(transport.wait_ready().await.is_err());
        assert!(datagrams.receive().await.is_err());
        assert!(datagrams.local_addresses().is_empty());
        tokio::time::timeout(Duration::from_secs(1), peer)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(transport.traffic().snapshot()["driver_active"], 0);
        assert_eq!(transport.traffic().pending_assemblies(), 0);
        assert_eq!(
            transport.traffic().snapshot()["protocol"]["queue_pending"],
            0
        );
        assert!(
            transport.traffic().snapshot()["protocol"]["failure"]
                .as_str()
                .unwrap()
                .contains("whole attempt deadline")
        );
    }

    #[tokio::test]
    async fn dropping_during_tls_startup_retires_the_socket_without_waiting_for_its_timeout() {
        use crate::{irc_datagram::IrcFacility, irc_transport::IrcTransport};
        use std::time::Duration;
        use tokio::{io::AsyncReadExt, net::TcpListener, sync::oneshot};
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = listener.local_addr().unwrap();
        let (connected, accepted) = oneshot::channel();
        let peer = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            connected.send(()).unwrap();
            let mut data = Vec::new();
            socket.read_to_end(&mut data).await.unwrap();
        });
        let facility = IrcFacility {
            logical_id: "owned-tls-cancel".into(),
            native_url: format!("ircs://{server}/"),
            wss_url: "wss://localhost:1/webirc".into(),
            channel: "#owned".into(),
        };
        let transport = IrcTransport::from_facility(&facility, &[], Profile::slow(), None).unwrap();
        let datagrams = transport.bind_datagrams().unwrap();
        accepted.await.unwrap();
        assert!(datagrams.local_addresses().is_empty());
        drop(datagrams);
        tokio::time::timeout(Duration::from_millis(500), peer)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(transport.traffic().snapshot()["driver_active"], 0);
        assert_eq!(
            transport.traffic().snapshot()["protocol"]["qualification"]["ready"],
            false
        );
    }

    #[tokio::test]
    async fn immediate_rebind_keeps_the_new_route_ready_when_the_old_driver_retires() {
        use crate::{irc_datagram::IrcFacility, irc_transport::IrcTransport};
        use std::time::Duration;
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let mut workers = Vec::new();
            for _ in 0..2 {
                let (socket, _) = listener.accept().await.unwrap();
                workers.push(tokio::spawn(async move{
                    let(read,mut write)=socket.into_split();let mut lines=BufReader::new(read).lines();
                    let nick=lines.next_line().await.unwrap().unwrap().strip_prefix("NICK ").unwrap().to_string();
                    assert!(lines.next_line().await.unwrap().unwrap().starts_with("USER "));
                    write.write_all(format!(":fixture 001 {nick} :welcome\r\n:fixture 005 {nick} NICKLEN=32 :supported\r\n").as_bytes()).await.unwrap();
                    assert_eq!(lines.next_line().await.unwrap().unwrap(),"JOIN #owned");
                    write.write_all(format!(":{nick}!~u@localhost JOIN :#owned\r\n:fixture 366 {nick} #owned :names done\r\n").as_bytes()).await.unwrap();
                    while let Some(line)=lines.next_line().await.unwrap(){if line.starts_with("QUIT "){break;}}
                }));
            }
            for worker in workers {
                worker.await.unwrap();
            }
        });
        let facility = IrcFacility {
            logical_id: "owned-rebind".into(),
            native_url: format!("irc://{server}/"),
            wss_url: "wss://localhost:1/webirc".into(),
            channel: "#owned".into(),
        };
        let transport = IrcTransport::from_facility(&facility, &[], Profile::slow(), None).unwrap();
        let first = transport.bind_datagrams().unwrap();
        transport.wait_ready().await.unwrap();
        let old = first.local_addresses()[0].clone();
        drop(first);
        let second = transport.bind_datagrams().unwrap();
        transport.wait_ready().await.unwrap();
        let current = second.local_addresses()[0].clone();
        assert_ne!(old, current);
        tokio::time::timeout(Duration::from_secs(1), async {
            while transport.traffic().snapshot()["driver_active"] != 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let report = transport.traffic().snapshot();
        assert!(report["protocol"]["withdraw_ms"].is_null());
        assert_eq!(report["protocol"]["qualification"]["ready"], true);
        assert_eq!(second.local_addresses(), vec![current]);
        drop(second);
        tokio::time::timeout(Duration::from_secs(1), peer)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while transport.traffic().snapshot()["driver_active"] != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
}

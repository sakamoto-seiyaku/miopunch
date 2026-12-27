//! Explicit bounded ICE observation/candidate profile for native & browser RTC.
//! Empty preserves the existing no-server profile; this never configures TURN.
use miocube_types::network_policy::{
    CustomNodeCapability, CustomNodeSpec, ObservationRule, ObservationTransportKind,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

const MAX_OBSERVERS: usize = 8;
const MAX_ADDRESSES: usize = 8;
const MAX_SDP_BYTES: usize = 65536;
const DEFAULT_STUN_PORT: u16 = 3478;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RtcIceProfile {
    #[serde(default)]
    pub stun_servers: Vec<String>,
    /// Native socket binding addresses for this attempt, independent of the
    /// candidate publication filter. Empty keeps dual-stack wildcard binding.
    /// Each explicit address binds an ephemeral UDP port; no TURN is enabled.
    #[serde(default)]
    pub local_bind_addresses: Vec<IpAddr>,
    /// Optional finite address publication restriction, applied after gathering.
    /// Local base addresses may remain in stats and related-address attributes.
    #[serde(default)]
    pub candidate_addresses: Vec<IpAddr>,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn is_ipv6_link_local(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xffc0) == 0xfe80
}

fn is_ipv6_mapped_v4(ip: Ipv6Addr) -> bool {
    ip.to_ipv4_mapped().is_some()
}

/// Validates a routable unicast IPv4 or IPv6 address (including IPv6 global
/// unicast and ULA `fc00::/7`) for explicit bind / publication lists.
fn is_valid_routable_ip(address: IpAddr) -> bool {
    if address.is_unspecified() || address.is_loopback() || address.is_multicast() {
        return false;
    }
    match address {
        IpAddr::V4(v4) => !v4.is_link_local() && !v4.is_broadcast(),
        IpAddr::V6(v6) => !is_ipv6_link_local(v6) && !is_ipv6_mapped_v4(v6),
    }
}

/// Validates an IPv4/IPv6 ICE candidate address. Rejects loopback unless
/// explicitly listed in `candidate_addresses`, as well as unspecified,
/// multicast, IPv4-mapped IPv6, and non-routable link-local IPs.
fn is_valid_candidate_ip(address: IpAddr, allow_loopback: bool) -> bool {
    if address.is_unspecified() || address.is_multicast() {
        return false;
    }
    if address.is_loopback() && !allow_loopback {
        return false;
    }
    match address {
        IpAddr::V4(v4) => !v4.is_link_local() && !v4.is_broadcast(),
        IpAddr::V6(v6) => !is_ipv6_link_local(v6) && !is_ipv6_mapped_v4(v6),
    }
}

/// Validates an explicit STUN observer IP (loopback allowed for local test
/// observers; unspecified, multicast, link-local, and IPv4-mapped rejected).
fn is_valid_observer_ip(address: IpAddr) -> bool {
    is_valid_candidate_ip(address, true)
}

fn is_valid_stun_domain(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if host.starts_with('.') || host.ends_with('.') || !host.contains('.') {
        return false;
    }
    let mut last_label = "";
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        if label.starts_with('-') || label.ends_with('-') {
            return false;
        }
        if !label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return false;
        }
        last_label = label;
    }
    // Reject all-numeric final labels (e.g. malformed numeric IP strings).
    !last_label.bytes().all(|byte| byte.is_ascii_digit())
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum ObserverHost {
    Ip(IpAddr),
    Domain(String),
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct ObserverEndpoint {
    host: ObserverHost,
    port: u16,
}

impl ObserverEndpoint {
    fn to_stun_uri(&self) -> String {
        match &self.host {
            ObserverHost::Ip(IpAddr::V4(ip)) => format!("stun:{ip}:{}", self.port),
            ObserverHost::Ip(IpAddr::V6(ip)) => format!("stun:[{ip}]:{}", self.port),
            ObserverHost::Domain(domain) => format!("stun:{domain}:{}", self.port),
        }
    }

    fn to_observation_resource(&self) -> String {
        match &self.host {
            ObserverHost::Ip(IpAddr::V4(ip)) => format!("stun://{ip}:{}/", self.port),
            ObserverHost::Ip(IpAddr::V6(ip)) => format!("stun://[{ip}]:{}/", self.port),
            ObserverHost::Domain(domain) => format!("stun://{domain}:{}/", self.port),
        }
    }
}

fn parse_host_port(authority: &str) -> Option<(&str, u16)> {
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('?')
        || authority.contains('#')
        || authority.contains('/')
        || authority.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        if tail.is_empty() {
            return Some((host, DEFAULT_STUN_PORT));
        }
        let port_str = tail.strip_prefix(':')?;
        let port: u16 = port_str.parse().ok()?;
        if port == 0 {
            return None;
        }
        return Some((host, port));
    }
    // Unbracketed multi-colon strings are ambiguous IPv6 literals; require brackets.
    if let Some((host, port_str)) = authority.rsplit_once(':') {
        if host.contains(':') {
            return None;
        }
        let port: u16 = port_str.parse().ok()?;
        if port == 0 {
            return None;
        }
        Some((host, port))
    } else {
        Some((authority, DEFAULT_STUN_PORT))
    }
}

fn parse_stun_endpoint(value: &str, allow_authority_url: bool) -> Option<ObserverEndpoint> {
    let trimmed = value.trim();
    let (scheme, remainder) = trimmed.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("stun") {
        return None;
    }
    let authority = if let Some(after_slashes) = remainder.strip_prefix("//") {
        if !allow_authority_url {
            return None;
        }
        after_slashes.split('/').next()?
    } else {
        remainder
    };
    let (raw_host, port) = parse_host_port(authority)?;
    if let Ok(ip) = raw_host.parse::<IpAddr>() {
        if !is_valid_observer_ip(ip) {
            return None;
        }
        return Some(ObserverEndpoint {
            host: ObserverHost::Ip(ip),
            port,
        });
    }
    let normalized = raw_host.trim_end_matches('.').to_ascii_lowercase();
    if !is_valid_stun_domain(&normalized) {
        return None;
    }
    Some(ObserverEndpoint {
        host: ObserverHost::Domain(normalized),
        port,
    })
}

/// Extract enabled STUN server URIs (`stun:host:port`) from ordered
/// `ObservationRule` entries in user priority order, resolving any matching
/// `CustomNodeSpec` entries and deduplicating while preserving order.
pub fn ice_servers_from_observation_rules(
    rules: &[ObservationRule],
    custom_nodes: &[CustomNodeSpec],
) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut servers = Vec::new();
    for rule in rules {
        if !rule.enabled || rule.kind != ObservationTransportKind::Stun {
            continue;
        }
        let raw_url = custom_nodes
            .iter()
            .find(|node| {
                node.capabilities.contains(&CustomNodeCapability::Observation)
                    && (node.id == rule.url || node.url.eq_ignore_ascii_case(&rule.url))
            })
            .map(|node| node.url.as_str())
            .unwrap_or(rule.url.as_str());
        let Some(endpoint) = parse_stun_endpoint(raw_url, true) else {
            continue;
        };
        if seen.insert(endpoint.clone()) {
            servers.push(endpoint.to_stun_uri());
            if servers.len() >= MAX_OBSERVERS {
                break;
            }
        }
    }
    servers
}

impl RtcIceProfile {
    pub fn from_observation_rules(
        rules: &[ObservationRule],
        custom_nodes: &[CustomNodeSpec],
    ) -> Self {
        Self {
            stun_servers: ice_servers_from_observation_rules(rules, custom_nodes),
            ..Default::default()
        }
    }

    pub fn validate(&self) -> io::Result<()> {
        if self.stun_servers.len() > MAX_OBSERVERS
            || self.candidate_addresses.len() > MAX_ADDRESSES
            || self.local_bind_addresses.len() > MAX_ADDRESSES
        {
            return Err(invalid(
                "RTC observation/candidate profile exceeds its bounds",
            ));
        }
        let mut bindings = BTreeSet::new();
        for address in &self.local_bind_addresses {
            if !is_valid_routable_ip(*address) || !bindings.insert(*address) {
                return Err(invalid("RTC local binding address is invalid"));
            }
        }
        let mut observers = BTreeSet::new();
        for url in &self.stun_servers {
            let endpoint = parse_stun_endpoint(url, false).ok_or_else(|| {
                invalid("RTC observer must be a valid stun: host or IP address and port")
            })?;
            if !observers.insert(endpoint) {
                return Err(invalid("RTC observer address or duplicate is invalid"));
            }
        }
        let mut addresses = BTreeSet::new();
        for address in &self.candidate_addresses {
            if !is_valid_candidate_ip(*address, true) || !addresses.insert(*address) {
                return Err(invalid("RTC candidate publication address is invalid"));
            }
        }
        if !self.candidate_addresses.is_empty() && self.stun_servers.is_empty() {
            return Err(invalid(
                "restricted RTC publication requires an explicit observer",
            ));
        }
        Ok(())
    }

    pub fn native_bind_addresses(&self) -> Vec<SocketAddr> {
        if self.local_bind_addresses.is_empty() {
            vec![
                SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
                SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
            ]
        } else {
            self.local_bind_addresses
                .iter()
                .map(|address| SocketAddr::new(*address, 0))
                .collect()
        }
    }

    pub fn check_allowed(&self, disabled: &[String]) -> io::Result<()> {
        self.validate()?;
        if self.stun_servers.iter().any(|url| {
            let target = parse_stun_endpoint(url, true);
            target.is_some()
                && disabled
                    .iter()
                    .any(|entry| parse_stun_endpoint(entry, true) == target)
        }) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "RTC observer is disabled",
            ));
        }
        Ok(())
    }

    /// Existing native resource identities use authority URLs; WebRTC uses its
    /// standardized opaque STUN URI. Both refer to the same explicit observer.
    pub fn observation_resources(&self) -> io::Result<Vec<String>> {
        self.validate()?;
        Ok(self
            .stun_servers
            .iter()
            .map(|url| {
                parse_stun_endpoint(url, false)
                    .expect("validated observer endpoint")
                    .to_observation_resource()
            })
            .collect())
    }

    fn candidate_allowed(&self, line: &str) -> io::Result<bool> {
        let trimmed = line.trim();
        let body = trimmed
            .strip_prefix("a=candidate:")
            .or_else(|| trimmed.strip_prefix("candidate:"))
            .unwrap_or(trimmed);
        let fields: Vec<_> = body.split_ascii_whitespace().collect();
        if fields.len() < 8 || fields[6] != "typ" {
            return Err(invalid("RTC candidate is malformed"));
        }
        if fields[7] == "relay" {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "RTC direct profile rejects relay candidates",
            ));
        }
        let raw_addr = fields[4].split('%').next().unwrap_or(fields[4]);
        let parsed_ip = raw_addr.parse::<IpAddr>().ok();
        let allow_loopback = self.candidate_addresses.iter().any(|ip| ip.is_loopback());
        if let Some(ip) = parsed_ip {
            if !is_valid_candidate_ip(ip, allow_loopback) {
                return Ok(false);
            }
        } else if !raw_addr.to_ascii_lowercase().ends_with(".local") {
            return Ok(false);
        }
        if self.candidate_addresses.is_empty() {
            return Ok(true);
        }
        Ok(fields[1] == "1"
            && fields[2].eq_ignore_ascii_case("udp")
            && fields[5].parse::<u16>().is_ok_and(|port| port != 0)
            && parsed_ip.is_some_and(|address| self.candidate_addresses.contains(&address)))
    }

    /// Filter one local trickle ICE candidate against this profile.
    pub fn allow_local_candidate(&self, candidate: &str) -> io::Result<bool> {
        self.validate()?;
        self.candidate_allowed(candidate)
    }

    /// Validate one remote trickle ICE candidate against this profile.
    pub fn check_remote_candidate(&self, candidate: &str) -> io::Result<()> {
        self.validate()?;
        if !self.candidate_allowed(candidate)? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "RTC peer candidate is outside the explicit profile",
            ));
        }
        Ok(())
    }

    /// Keep the actual gathered SDP and remove only disallowed candidate lines.
    /// This is not a fabricated address or a separate signaling protocol.
    pub fn local_sdp(&self, sdp: &str) -> io::Result<String> {
        if sdp.len() > MAX_SDP_BYTES {
            return Err(invalid("RTC description exceeds its bound"));
        }
        self.validate()?;
        let mut published = String::with_capacity(sdp.len());
        for line in sdp.split_inclusive('\n') {
            if line.starts_with("a=candidate:") && !self.candidate_allowed(line)? {
                continue;
            }
            published.push_str(line);
        }
        Ok(published)
    }

    /// A peer cannot bypass this profile by supplying an unpublished host route.
    pub fn check_remote_sdp(&self, sdp: &str) -> io::Result<()> {
        if sdp.len() > MAX_SDP_BYTES {
            return Err(invalid("RTC description exceeds its bound"));
        }
        self.validate()?;
        for line in sdp.lines().filter(|line| line.starts_with("a=candidate:")) {
            if !self.candidate_allowed(line)? {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "RTC peer candidate is outside the explicit profile",
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod ice_profile_contract_tests {
    use crate::{
        rtc_ice_profile::{RtcIceProfile, ice_servers_from_observation_rules},
        rtc_transport::RtcTransport,
    };
    use miocube_types::network_policy::{
        CustomNodeCapability, CustomNodeSpec, ObservationRule, ObservationTransportKind,
    };
    use std::collections::BTreeSet;

    const SDP: &str = "v=0\r\na=ice-ufrag:test\r\na=candidate:1 1 udp 2122260223 10.203.1.2 42111 typ host\r\na=candidate:2 1 udp 1686052607 198.18.11.2 42111 typ srflx raddr 10.203.1.2 rport 42111\r\na=end-of-candidates\r\n";

    #[test]
    fn explicit_observer_profile_preserves_empty_defaults_and_excludes_private_candidates() {
        let empty = RtcTransport::new();
        assert!(empty.ice_profile().stun_servers.is_empty());
        assert_eq!(empty.ice_profile().local_sdp(SDP).unwrap(), SDP);
        let profile = RtcIceProfile {
            stun_servers: vec!["stun:198.18.0.10:3478".into()],
            candidate_addresses: vec![
                "198.18.11.2".parse().unwrap(),
                "198.18.12.2".parse().unwrap(),
            ],
            ..Default::default()
        };
        let transport = RtcTransport::with_ice_profile(profile).unwrap();
        let published = transport.ice_profile().local_sdp(SDP).unwrap();
        assert!(!published.contains("typ host"));
        assert!(published.contains("198.18.11.2 42111 typ srflx"));
        assert!(published.contains("raddr 10.203.1.2 rport 42111"));
        assert!(published.contains("a=ice-ufrag:test\r\n"));
        transport
            .ice_profile()
            .check_remote_sdp(&published)
            .unwrap();
        assert!(transport.ice_profile().check_remote_sdp(SDP).is_err());
        assert!(
            transport
                .ice_profile()
                .check_allowed(&["stun:198.18.0.10:3478".into()])
                .is_err()
        );
    }

    #[test]
    fn observer_profile_accepts_domain_and_ipv6_stun_and_refuses_turn_or_invalid() {
        let mut profile = RtcIceProfile::default();
        for url in [
            "stun:stun.cloudflare.com:3478",
            "stun:stun.l.google.com:19302",
            "stun:[2001:db8::10]:3478",
            "stun:198.18.0.10:3478",
        ] {
            profile.stun_servers = vec![url.into()];
            assert!(
                RtcTransport::with_ice_profile(profile.clone()).is_ok(),
                "{url}"
            );
        }
        for url in [
            "turn:198.18.0.10:3478",
            "stun:user@198.18.0.10:3478",
            "stun:198.18.0.10:0",
            "stun:stun.cloudflare.com:0",
            "stun:[::]:3478",
            "stun:[fe80::1]:3478",
            "stun:[::ffff:192.0.2.1]:3478",
            "stun:singlelabel:3478",
            "stun:stun.cloudflare.com:3478?transport=udp",
        ] {
            profile.stun_servers = vec![url.into()];
            assert!(
                RtcTransport::with_ice_profile(profile.clone()).is_err(),
                "{url}"
            );
        }
        profile.stun_servers = vec!["stun:198.18.0.10:3478".into(); 3];
        assert!(RtcTransport::with_ice_profile(profile).is_err());
        let relay = SDP.replace("typ srflx", "typ relay");
        assert!(RtcIceProfile::default().check_remote_sdp(&relay).is_err());
    }

    #[test]
    fn dual_stack_ipv6_candidates_and_bindings_are_supported_while_rejecting_non_routable() {
        let profile = RtcIceProfile {
            stun_servers: vec!["stun:stun.cloudflare.com:3478".into()],
            local_bind_addresses: vec![
                "10.203.1.2".parse().unwrap(),
                "2001:db8::1".parse().unwrap(),
                "fd12:3456:789a::1".parse().unwrap(),
            ],
            candidate_addresses: vec![
                "2001:db8::2".parse().unwrap(),
                "fd12:3456:789a::2".parse().unwrap(),
            ],
        };
        profile.validate().unwrap();
        let ipv6_sdp = concat!(
            "v=0\r\n",
            "a=candidate:1 1 udp 2122260223 2001:db8::2 42111 typ host\r\n",
            "a=candidate:2 1 udp 2122260222 fd12:3456:789a::2 42112 typ srflx raddr fd12:3456:789a::1 rport 42112\r\n",
            "a=candidate:3 1 udp 2122260221 fe80::1 42113 typ host\r\n",
            "a=candidate:4 1 udp 2122260220 ::ffff:192.0.2.1 42114 typ host\r\n",
            "a=end-of-candidates\r\n",
        );
        let published = profile.local_sdp(ipv6_sdp).unwrap();
        assert!(published.contains("2001:db8::2"));
        assert!(published.contains("fd12:3456:789a::2"));
        assert!(!published.contains("fe80::1"));
        assert!(!published.contains("::ffff:192.0.2.1"));
        profile.check_remote_sdp(&published).unwrap();

        let empty = RtcIceProfile::default();
        assert_eq!(empty.native_bind_addresses().len(), 2);
        // Production default profile rejects loopback unless explicitly allowlisted.
        assert!(!empty.allow_local_candidate("candidate:1 1 udp 2122260223 ::1 5000 typ host").unwrap());
        assert!(!empty.allow_local_candidate("candidate:1 1 udp 2122260223 127.0.0.1 5000 typ host").unwrap());
        assert!(empty.allow_local_candidate("candidate:1 1 udp 2122260223 2001:db8::2 5000 typ host").unwrap());
        assert!(!empty.allow_local_candidate("candidate:1 1 udp 2122260223 fe80::1 5000 typ host").unwrap());
        assert!(!empty.allow_local_candidate("candidate:1 1 udp 2122260223 :: 5000 typ host").unwrap());
        let loopback_allowed = RtcIceProfile {
            stun_servers: vec!["stun:[::1]:3478".into()],
            candidate_addresses: vec!["::1".parse().unwrap()],
            ..RtcIceProfile::default()
        };
        assert!(loopback_allowed.allow_local_candidate("candidate:1 1 udp 2122260223 ::1 5000 typ host").unwrap());
    }

    #[test]
    fn observation_rules_extract_enabled_stun_servers_in_priority_order() {
        let custom = vec![CustomNodeSpec {
            id: "custom-stun".into(),
            url: "stun://stun.custom.example:5349".into(),
            label: None,
            auth_token: None,
            capabilities: BTreeSet::from([CustomNodeCapability::Observation]),
        }];
        let rules = vec![
            ObservationRule {
                kind: ObservationTransportKind::HttpsObserve,
                url: "https://observe.jasper1024.com".into(),
                enabled: true,
            },
            ObservationRule {
                kind: ObservationTransportKind::Stun,
                url: "stun://stun.l.google.com:19302".into(),
                enabled: false,
            },
            ObservationRule {
                kind: ObservationTransportKind::Stun,
                url: "custom-stun".into(),
                enabled: true,
            },
            ObservationRule {
                kind: ObservationTransportKind::Stun,
                url: "stun://stun.cloudflare.com:3478".into(),
                enabled: true,
            },
            ObservationRule {
                kind: ObservationTransportKind::Stun,
                url: "stun:stun.cloudflare.com:3478".into(),
                enabled: true,
            },
        ];
        assert_eq!(
            ice_servers_from_observation_rules(&rules, &custom),
            vec![
                "stun:stun.custom.example:5349".to_owned(),
                "stun:stun.cloudflare.com:3478".to_owned(),
            ]
        );
    }

    #[test]
    fn native_socket_bindings_are_bounded_and_do_not_restrict_published_candidates() {
        let mut profile = RtcIceProfile {
            local_bind_addresses: vec!["10.203.1.2".parse().unwrap()],
            ..Default::default()
        };
        profile.validate().unwrap();
        assert_eq!(profile.local_sdp(SDP).unwrap(), SDP);
        profile.check_remote_sdp(SDP).unwrap();
        for address in [
            "0.0.0.0",
            "127.0.0.1",
            "169.254.1.1",
            "224.0.0.1",
            "::",
            "::1",
            "fe80::1",
            "ff02::1",
            "::ffff:192.0.2.1",
        ] {
            profile.local_bind_addresses = vec![address.parse().unwrap()];
            assert!(profile.validate().is_err(), "{address}");
        }
        profile.local_bind_addresses = vec!["10.203.1.2".parse().unwrap(); 2];
        assert!(profile.validate().is_err());
        profile.local_bind_addresses = (1..=9)
            .map(|last| std::net::IpAddr::from([10, 203, 1, last]))
            .collect();
        assert!(profile.validate().is_err());
        let old = r#"{"stun_servers":[],"candidate_addresses":[]}"#;
        assert!(
            serde_json::from_str::<RtcIceProfile>(old)
                .unwrap()
                .local_bind_addresses
                .is_empty()
        );
    }
}

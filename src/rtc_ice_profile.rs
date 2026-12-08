//! Explicit bounded ICE observation/candidate profile for the experimental actor.
//! Empty preserves the existing no-server profile; this never configures TURN.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, io, net::IpAddr, net::SocketAddr};

const MAX_OBSERVERS: usize = 2;
const MAX_ADDRESSES: usize = 8;
const MAX_SDP_BYTES: usize = 65536;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RtcIceProfile {
    #[serde(default)]
    pub stun_servers: Vec<String>,
    /// Native socket binding addresses for this attempt, independent of the
    /// candidate publication filter. Empty keeps the library's wildcard binding.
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

fn observer_address(value: &str) -> Option<SocketAddr> {
    let (scheme, remainder) = value.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("stun") {
        return None;
    }
    let resource: iroh::RelayUrl = format!(
        "stun://{}",
        remainder.strip_prefix("//").unwrap_or(remainder)
    )
    .parse()
    .ok()?;
    if !resource.username().is_empty() || resource.password().is_some() {
        return None;
    }
    Some(SocketAddr::new(
        resource.host_str()?.parse().ok()?,
        resource.port().unwrap_or(3478),
    ))
}

impl RtcIceProfile {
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
            if !address.is_ipv4()
                || address.is_unspecified()
                || address.is_loopback()
                || address.is_multicast()
                || matches!(address, IpAddr::V4(value) if value.is_link_local())
                || !bindings.insert(*address)
            {
                return Err(invalid("RTC local binding address is invalid"));
            }
        }
        let mut observers = BTreeSet::new();
        for url in &self.stun_servers {
            // This first explicit experiment uses numeric IPv4 observers only.
            // No credentials, DNS aliases, TURN or implicit public resources.
            let address: SocketAddr = url
                .strip_prefix("stun:")
                .ok_or_else(|| invalid("RTC profile accepts only explicit STUN observers"))?
                .parse()
                .map_err(|_| invalid("RTC observer must be a numeric address and port"))?;
            if !address.is_ipv4()
                || address.port() == 0
                || address.ip().is_unspecified()
                || address.ip().is_multicast()
                || !observers.insert(address)
            {
                return Err(invalid("RTC observer address or duplicate is invalid"));
            }
        }
        let mut addresses = BTreeSet::new();
        for address in &self.candidate_addresses {
            if !address.is_ipv4()
                || address.is_unspecified()
                || address.is_loopback()
                || address.is_multicast()
                || matches!(address, IpAddr::V4(value) if value.is_link_local())
                || !addresses.insert(*address)
            {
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

    pub(crate) fn native_bind_addresses(&self) -> Vec<SocketAddr> {
        if self.local_bind_addresses.is_empty() {
            vec![SocketAddr::from(([0, 0, 0, 0], 0))]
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
            disabled.iter().any(|entry| {
                observer_address(entry).is_some()
                    && observer_address(entry) == observer_address(url)
            })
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
                format!(
                    "stun://{}/",
                    observer_address(url).expect("validated observer address")
                )
            })
            .collect())
    }

    fn candidate_allowed(&self, line: &str) -> io::Result<bool> {
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        if fields.len() < 8 || fields[6] != "typ" {
            return Err(invalid("RTC candidate is malformed"));
        }
        if fields[7] == "relay" {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "RTC direct profile rejects relay candidates",
            ));
        }
        if self.candidate_addresses.is_empty() {
            return Ok(true);
        }
        let address = fields[4].parse::<IpAddr>().ok();
        Ok(fields[1] == "1"
            && fields[2].eq_ignore_ascii_case("udp")
            && fields[5].parse::<u16>().is_ok_and(|port| port != 0)
            && address.is_some_and(|address| self.candidate_addresses.contains(&address)))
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
    use crate::resources::{Resource, ResourceConfig, ResourceUse};
    use crate::{rtc_ice_profile::RtcIceProfile, rtc_transport::RtcTransport};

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
    fn observer_profile_refuses_turn_credentials_unbounded_or_relay_candidates() {
        let mut profile = RtcIceProfile::default();
        for url in [
            "turn:198.18.0.10:3478",
            "stun:user@198.18.0.10:3478",
            "stun:198.18.0.10:0",
            "stun:public.example:3478",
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
    fn explicit_observer_uses_existing_resource_identity_and_cannot_bypass_disabled_aliases() {
        let profile = RtcIceProfile {
            stun_servers: vec!["stun:198.18.0.10:3478".into()],
            candidate_addresses: vec![],
            ..Default::default()
        };
        assert_eq!(
            profile.observation_resources().unwrap(),
            ["stun://198.18.0.10:3478/".to_string()]
        );
        let mut configuration = ResourceConfig::default();
        configuration
            .import_trusted_replacement(vec![Resource {
                url: "stun://198.18.0.10:3478/".into(),
                uses: [ResourceUse::Observation].into(),
                limitation: "owned observation component".into(),
            }])
            .unwrap();
        assert!(configuration.allows("stun://198.18.0.10:3478/", ResourceUse::Observation));
        assert!(
            profile
                .check_allowed(&["stun://198.18.0.10:3478/".into()])
                .is_err()
        );
        assert!(
            profile
                .check_allowed(&["stun://198.18.0.10/ignored-path".into()])
                .is_err()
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
        for address in ["0.0.0.0", "127.0.0.1", "169.254.1.1", "224.0.0.1", "::1"] {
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

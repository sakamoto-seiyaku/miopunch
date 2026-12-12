//! Permission scopes for configured network facilities. Paths never grant a
//! separate permission; a grant or denial applies only to its named purpose.

use std::{collections::BTreeSet, fmt};

use iroh::RelayUrl;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum ResourceUse {
    Observation,
    Lookup,
    Signaling,
    DataRelay,
}

/// Native grants keep STUN's explicit port. Browser ICE treats the omitted
/// port as 3478 on input; native denials compare that way without changing grants.
#[derive(Clone, Debug)]
pub struct ResourceOrigin {
    scheme: String,
    host: String,
    port: Option<u16>,
    // URL host normalization after stripping dots can reinterpret a numeric
    // domain. Keep that identity for native observation keys and denials,
    // without widening the set of destinations accepted by the send path.
    contact_host_override: Option<String>,
}

fn host(url: &RelayUrl) -> Option<&str> {
    let host = url.host_str()?.trim_end_matches('.');
    (!host.is_empty() && url.username().is_empty() && url.password().is_none()).then_some(host)
}

impl ResourceOrigin {
    pub fn native(value: &str) -> Option<Self> {
        let url: RelayUrl = value.parse().ok()?;
        let mut origin = Self::from_url(&url)?;
        let mut normalized = std::ops::Deref::deref(&url).clone();
        normalized.set_host(Some(&origin.host)).ok()?;
        let canonical = normalized.host_str()?;
        if canonical != origin.host {
            origin.contact_host_override = Some(canonical.to_owned());
        }
        Some(origin)
    }

    pub fn browser(value: &str) -> Option<Self> {
        let url: RelayUrl = match value.split_once(':') {
            Some((scheme, rest))
                if scheme.eq_ignore_ascii_case("stun") && !rest.starts_with("//") =>
            {
                format!("stun://{rest}").parse().ok()?
            }
            _ => value.parse().ok()?,
        };
        let mut origin = Self::from_url(&url)?;
        origin.port = origin.contact_port();
        Some(origin)
    }

    fn from_url(url: &RelayUrl) -> Option<Self> {
        Some(Self {
            scheme: url.scheme().to_owned(),
            host: host(url)?.to_ascii_lowercase(),
            port: url.port(),
            contact_host_override: None,
        })
    }

    pub fn scheme(&self) -> &str {
        &self.scheme
    }

    fn contact_host(&self) -> &str {
        self.contact_host_override.as_deref().unwrap_or(&self.host)
    }

    fn contact_port(&self) -> Option<u16> {
        match (self.scheme(), self.port) {
            ("stun" | "stun+tcp", None) => Some(3478),
            (_, port) => port,
        }
    }

    pub fn grants(
        &self,
        uses: &BTreeSet<ResourceUse>,
        destination: &Self,
        usage: ResourceUse,
    ) -> bool {
        uses.contains(&usage)
            && self.matches(destination.scheme(), &destination.host, destination.port)
    }

    /// Check the already-parsed native send destination against a startup
    /// grant. No allocation, configuration lookup or URL parsing on send.
    pub fn grants_relay(
        &self,
        uses: &BTreeSet<ResourceUse>,
        destination: &RelayUrl,
        usage: ResourceUse,
    ) -> bool {
        uses.contains(&usage)
            && host(destination)
                .is_some_and(|host| self.matches(destination.scheme(), host, destination.port()))
    }

    fn matches(&self, scheme: &str, host: &str, port: Option<u16>) -> bool {
        self.scheme == scheme && self.port == port && self.host.eq_ignore_ascii_case(host)
    }

    /// Contact identity is also used to deduplicate migration facilities.
    pub fn same_contact(&self, other: &Self) -> bool {
        self.scheme() == other.scheme()
            && self.contact_host() == other.contact_host()
            && self.contact_port() == other.contact_port()
    }

    pub fn denies(&self, purpose: ResourceUse, destination: &Self, usage: ResourceUse) -> bool {
        purpose == usage && self.same_contact(destination)
    }
}

/// Stable spelling used by native observation overrides and accounting.
impl fmt::Display for ResourceOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}://{}", self.scheme(), self.contact_host())?;
        if let Some(port) = self.port {
            write!(f, ":{port}")?;
        }
        f.write_str("/")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ResourceUse::{DataRelay, Lookup, Observation, Signaling};

    #[test]
    fn port_equivalence_depends_on_host_policy_and_purpose() {
        for scheme in ["stun", "stun+tcp"] {
            for port in ["", ":3478", ":5349"] {
                let configured = format!("{scheme}://Observer.Example.{port}/one");
                let native = ResourceOrigin::native(&configured).unwrap();
                let browser = ResourceOrigin::browser(&configured).unwrap();
                for other in ["", ":3478", ":5349"] {
                    let target = format!("{scheme}://observer.example{other}/two?q=1");
                    let relay = target.parse().unwrap();
                    let n = ResourceOrigin::native(&target).unwrap();
                    let b = ResourceOrigin::browser(&target).unwrap();
                    let alias = (port == ":5349") == (other == ":5349");
                    for purpose in [Observation, Lookup, Signaling, DataRelay] {
                        let uses = [purpose].into();
                        for usage in [Observation, Lookup, Signaling, DataRelay] {
                            let exact = purpose == usage && port == other;
                            let contact = purpose == usage && alias;
                            assert_eq!(native.grants(&uses, &n, usage), exact, "{target}");
                            assert_eq!(
                                native.grants_relay(&uses, &relay, usage),
                                exact,
                                "{target}"
                            );
                            assert_eq!(native.denies(purpose, &n, usage), contact, "{target}");
                            assert_eq!(browser.grants(&uses, &b, usage), contact, "{target}");
                            assert_eq!(browser.denies(purpose, &b, usage), contact, "{target}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn browser_shorthand_does_not_change_native_keys_or_cross_schemes() {
        let short = "STUN:example.org:3478";
        assert!(ResourceOrigin::native(short).is_none());
        let observer = ResourceOrigin::browser(short).unwrap();
        let same = ResourceOrigin::browser("stun://EXAMPLE.ORG./").unwrap();
        assert!(observer.same_contact(&same));
        let tcp = ResourceOrigin::browser("stun+tcp://example.org").unwrap();
        assert!(!observer.same_contact(&tcp));
        for invalid in ["stun:user@example.org", "stun://./", "turn:example.org"] {
            assert!(ResourceOrigin::browser(invalid).is_none(), "{invalid}");
        }
        for (value, key) in [
            (
                "https://Relay.Example.:443/path?q=1",
                "https://relay.example/",
            ),
            ("stun://Observer.Example./", "stun://observer.example/"),
            (
                "stun://Observer.Example:3478/x",
                "stun://observer.example:3478/",
            ),
        ] {
            assert_eq!(ResourceOrigin::native(value).unwrap().to_string(), key);
        }
    }
}

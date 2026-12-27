//! Complete invitation material, carried unchanged by text, links and QR hosts.
//! Contact hints are not authorization. No genesis seed or admission secret is
//! represented here; only a precode may contain its short-lived bearer token.
use std::{collections::BTreeSet, fmt, io};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use iroh::{EndpointAddr, RelayUrl};
use miocube_types::{
    host_ipc::LocalApiSecret,
    network_policy::{
        CustomNodeCapability, CustomNodeSpec, DataRelayRule, NetworkAccessPolicy,
        OFFICIAL_IRC_SIGNALING_URL, OFFICIAL_IROH_RELAY_URL, OFFICIAL_MQTT_SIGNALING_URL,
        ObservationRule, ObservationTransportKind, SignalingRule, SignalingTransportKind,
    },
};
use p2panda_core::{Hash, VerifyingKey};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zeroize::{Zeroize, Zeroizing};

use crate::management_auth::NetworkAnchor;

pub const MAX_CONTACT_ADDRESSES: usize = 32;
pub const MAX_BOOTSTRAP_RELAYS: usize = 16;
pub const MAX_BOOTSTRAP_SIGNALING: usize = 16;
const MAX_RELAY_AUTH_TOKEN_LEN: usize = 1024;

pub const MAX_INVITATION_BYTES: usize = 32 * 1024;
pub const LINK: &str = "miocube://invite/";

const fn default_true() -> bool {
    true
}

/// A single relay hint carried in a portable invitation bootstrap contact.
///
/// The optional `auth_token` is redacted in `Debug` output and wiped in `Drop`.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootstrapRelay {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_token: Option<String>,
    #[serde(default = "default_true")]
    pub data_relay: bool,
}

impl fmt::Debug for BootstrapRelay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BootstrapRelay")
            .field("url", &self.url)
            .field(
                "auth_token",
                &self.auth_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("data_relay", &self.data_relay)
            .finish()
    }
}

impl Drop for BootstrapRelay {
    fn drop(&mut self) {
        if let Some(token) = self.auth_token.as_mut() {
            token.zeroize();
        }
    }
}

impl BootstrapRelay {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            auth_token: None,
            data_relay: true,
        }
    }

    pub fn with_auth_token(mut self, token: impl Into<String>) -> Self {
        self.auth_token = Some(token.into());
        self
    }

    pub fn with_data_relay(mut self, data_relay: bool) -> Self {
        self.data_relay = data_relay;
        self
    }

    pub fn validate(&self) -> io::Result<()> {
        let url: RelayUrl = self.url.parse().map_err(|_| invalid())?;
        if !valid_relay(&url) {
            return Err(invalid());
        }
        if let Some(token) = &self.auth_token {
            if token.is_empty()
                || token.len() > MAX_RELAY_AUTH_TOKEN_LEN
                || token.bytes().any(|b| !b.is_ascii_graphic())
            {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

/// Non-relay signaling channel hint carried in a portable invitation bootstrap contact.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BootstrapSignaling {
    Mqtt { url: String },
    Irc { url: String },
}

impl BootstrapSignaling {
    pub fn url(&self) -> &str {
        match self {
            Self::Mqtt { url } | Self::Irc { url } => url,
        }
    }

    pub fn validate(&self) -> io::Result<()> {
        let (url, allowed_schemes): (&str, &[&str]) = match self {
            Self::Mqtt { url } => (url, &["mqtt", "mqtts", "ws", "wss"]),
            Self::Irc { url } => (url, &["irc", "ircs"]),
        };
        if !valid_signaling_url(url, allowed_schemes) {
            return Err(invalid());
        }
        Ok(())
    }
}

/// Explicit relay and signaling hints shared by native, browser, and guest
/// invitation recipients for cold-start bootstrap.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootstrapContact {
    pub relays: Vec<BootstrapRelay>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signaling: Vec<BootstrapSignaling>,
}

impl BootstrapContact {
    pub fn validate(&self) -> io::Result<()> {
        if self.relays.len() > MAX_BOOTSTRAP_RELAYS
            || self.signaling.len() > MAX_BOOTSTRAP_SIGNALING
        {
            return Err(invalid());
        }
        for relay in &self.relays {
            relay.validate()?;
        }
        for channel in &self.signaling {
            channel.validate()?;
        }
        Ok(())
    }

    /// Projects the currently enabled external relays (with their custom auth
    /// tokens and data-relay flags) and MQTT/IRC signaling endpoints from a
    /// [`NetworkAccessPolicy`].
    pub fn from_policy(policy: &NetworkAccessPolicy) -> Self {
        let mut enabled_data_relays = BTreeSet::new();
        for rule in &policy.data_relays {
            if let DataRelayRule::ExternalRelay { url, enabled: true } = rule {
                enabled_data_relays.insert(canonical_url_key(url));
            }
        }

        let mut relays = Vec::new();
        let mut seen_relays = BTreeSet::new();

        let mut push_relay = |url: &str| {
            if relays.len() >= MAX_BOOTSTRAP_RELAYS {
                return;
            }
            let key = canonical_url_key(url);
            if key.is_empty() || !seen_relays.insert(key.clone()) {
                return;
            }
            let data_relay = enabled_data_relays.contains(&key);
            let auth_token = policy
                .relay_auth_token(url)
                .map(|secret| secret.as_str().to_owned());
            relays.push(BootstrapRelay {
                url: url.trim().to_owned(),
                auth_token,
                data_relay,
            });
        };

        for rule in &policy.data_relays {
            if let DataRelayRule::ExternalRelay { url, enabled: true } = rule {
                push_relay(url);
            }
        }
        for rule in &policy.signaling {
            if rule.enabled
                && rule.kind == SignalingTransportKind::IrohRelay
                && let Some(url) = &rule.url
            {
                push_relay(url);
            }
        }

        let mut signaling = Vec::new();
        let mut seen_signaling = BTreeSet::new();
        for rule in &policy.signaling {
            if !rule.enabled || signaling.len() >= MAX_BOOTSTRAP_SIGNALING {
                continue;
            }
            let Some(url) = &rule.url else {
                continue;
            };
            let trimmed = url.trim();
            let key = canonical_url_key(trimmed);
            if key.is_empty() {
                continue;
            }
            match rule.kind {
                SignalingTransportKind::Mqtt => {
                    if seen_signaling.insert(("mqtt", key)) {
                        signaling.push(BootstrapSignaling::Mqtt {
                            url: trimmed.to_owned(),
                        });
                    }
                }
                SignalingTransportKind::Irc => {
                    if seen_signaling.insert(("irc", key)) {
                        signaling.push(BootstrapSignaling::Irc {
                            url: trimmed.to_owned(),
                        });
                    }
                }
                SignalingTransportKind::IrohRelay | SignalingTransportKind::MemberRelay => {}
            }
        }

        Self { relays, signaling }
    }

    /// Ergonomic constructor from plain relay URLs (no token, `data_relay = true`).
    pub fn from_relay_urls(urls: impl IntoIterator<Item = String>) -> Self {
        Self {
            relays: urls.into_iter().map(BootstrapRelay::new).collect(),
            signaling: Vec::new(),
        }
    }

    /// Returns all bootstrap relay URLs (both data and signaling-only relays).
    pub fn relay_urls(&self) -> Vec<String> {
        self.relays.iter().map(|relay| relay.url.clone()).collect()
    }

    /// Returns only bootstrap relay URLs enabled for data relay forwarding.
    pub fn data_relay_urls(&self) -> Vec<String> {
        self.relays
            .iter()
            .filter(|relay| relay.data_relay)
            .map(|relay| relay.url.clone())
            .collect()
    }

    /// Strips private team relay bearer tokens and admission-secret-bound
    /// side-channel brokers before embedding this contact into an external
    /// [`crate::GuestInvitation`].
    ///
    /// By default (`allow_private_relay_tokens = false`, decision 1A), all
    /// token-gated private relays are stripped so external guests never learn
    /// private team relay bearer tokens.
    pub fn sanitize_for_guest(&mut self) {
        self.sanitize_for_guest_with_option(false);
    }

    /// Variant of [`Self::sanitize_for_guest`] that only keeps private
    /// token-gated relays when the caller explicitly authorizes issuing relay
    /// bootstrap credentials to this guest (`allow_private_relay_tokens = true`).
    pub fn sanitize_for_guest_with_option(&mut self, allow_private_relay_tokens: bool) {
        self.signaling.clear();
        let has_public_data_relay = self
            .relays
            .iter()
            .any(|relay| relay.data_relay && relay.auth_token.is_none());
        let has_any_public_relay = self.relays.iter().any(|relay| relay.auth_token.is_none());
        if has_public_data_relay {
            self.relays
                .retain(|relay| relay.data_relay && relay.auth_token.is_none());
        } else if has_any_public_relay {
            self.relays.retain(|relay| relay.auth_token.is_none());
        } else if !allow_private_relay_tokens {
            self.relays.retain(|relay| relay.auth_token.is_none());
        }
    }

    /// Removes any `TransportAddr::Relay` from `addr` that is not present in
    /// this sanitized guest bootstrap contact, preventing private relay URLs
    /// from leaking through `issuer` / `provider` endpoint hints.
    pub fn sanitize_endpoint_addr_for_guest(&self, addr: &EndpointAddr) -> EndpointAddr {
        let allowed: BTreeSet<String> = self
            .relays
            .iter()
            .map(|relay| canonical_url_key(&relay.url))
            .collect();
        let filtered = addr.addrs.iter().filter(|transport| match transport {
            iroh::TransportAddr::Relay(url) => allowed.contains(&canonical_url_key(url.as_str())),
            _ => true,
        });
        EndpointAddr::new(addr.id).with_addrs(filtered.cloned())
    }

    /// Builds a valid cold-start [`NetworkAccessPolicy`] seeded from this
    /// bootstrap contact before the encrypted Genesis policy register syncs.
    pub fn to_initial_policy(&self) -> NetworkAccessPolicy {
        if self.relays.is_empty() && self.signaling.is_empty() {
            return NetworkAccessPolicy::default_official();
        }

        let mut custom_nodes = Vec::new();
        let mut data_relays = Vec::new();
        let mut signaling = Vec::new();
        let mut observation = NetworkAccessPolicy::default_official().observation;
        let mut seen_obs_urls: BTreeSet<String> = observation
            .iter()
            .map(|rule| canonical_url_key(&rule.url))
            .collect();

        let mut seen_official_relay = false;
        for (idx, relay) in self.relays.iter().enumerate() {
            let clean_url = relay.url.trim().trim_end_matches('/').to_owned();
            if clean_url.is_empty() {
                continue;
            }
            let is_official =
                miocube_types::network_policy::is_official_iroh_relay_url(&clean_url);
            if is_official && relay.auth_token.is_none() {
                if !seen_official_relay {
                    seen_official_relay = true;
                    let handle = OFFICIAL_IROH_RELAY_URL.to_owned();
                    data_relays.push(DataRelayRule::ExternalRelay {
                        url: handle.clone(),
                        enabled: relay.data_relay,
                    });
                    signaling.push(SignalingRule {
                        kind: SignalingTransportKind::IrohRelay,
                        url: Some(handle.clone()),
                        enabled: true,
                    });
                    let obs_key = canonical_url_key(&handle);
                    if seen_obs_urls.insert(obs_key) {
                        observation.push(ObservationRule {
                            kind: ObservationTransportKind::IrohQad,
                            url: handle,
                            enabled: true,
                        });
                    }
                }
                continue;
            }
            let mut capabilities = BTreeSet::from([CustomNodeCapability::Signaling]);
            if relay.data_relay {
                capabilities.insert(CustomNodeCapability::DataRelay);
            }
            custom_nodes.push(CustomNodeSpec {
                id: format!("bootstrap-relay-{}", idx + 1),
                url: clean_url.clone(),
                label: None,
                auth_token: relay
                    .auth_token
                    .as_ref()
                    .map(|tok| LocalApiSecret::from(tok.clone())),
                capabilities,
            });
            data_relays.push(DataRelayRule::ExternalRelay {
                url: clean_url.clone(),
                enabled: relay.data_relay,
            });
            signaling.push(SignalingRule {
                kind: SignalingTransportKind::IrohRelay,
                url: Some(clean_url.clone()),
                enabled: true,
            });
            let obs_key = canonical_url_key(&clean_url);
            if seen_obs_urls.insert(obs_key) {
                observation.push(ObservationRule {
                    kind: ObservationTransportKind::IrohQad,
                    url: clean_url,
                    enabled: true,
                });
            }
        }

        data_relays.push(DataRelayRule::MemberOpportunistic { enabled: true });
        signaling.push(SignalingRule {
            kind: SignalingTransportKind::MemberRelay,
            url: None,
            enabled: true,
        });

        for (idx, channel) in self.signaling.iter().enumerate() {
            let clean_url = channel.url().trim().trim_end_matches('/').to_owned();
            if clean_url.is_empty() {
                continue;
            }
            let (kind, official_url) = match channel {
                BootstrapSignaling::Mqtt { .. } => {
                    (SignalingTransportKind::Mqtt, OFFICIAL_MQTT_SIGNALING_URL)
                }
                BootstrapSignaling::Irc { .. } => {
                    (SignalingTransportKind::Irc, OFFICIAL_IRC_SIGNALING_URL)
                }
            };
            if !clean_url.eq_ignore_ascii_case(official_url) {
                custom_nodes.push(CustomNodeSpec {
                    id: format!("bootstrap-signal-{}", idx + 1),
                    url: clean_url.clone(),
                    label: None,
                    auth_token: None,
                    capabilities: BTreeSet::from([CustomNodeCapability::Signaling]),
                });
            }
            signaling.push(SignalingRule {
                kind,
                url: Some(clean_url),
                enabled: true,
            });
        }

        NetworkAccessPolicy {
            revision: 0,
            updated_at_ms: 0,
            custom_nodes,
            data_relays,
            signaling,
            observation,
        }
    }
}

fn canonical_url_key(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

fn valid_signaling_url(raw: &str, allowed_schemes: &[&str]) -> bool {
    if raw.is_empty()
        || raw.contains('?')
        || raw.contains('#')
        || raw.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return false;
    }
    let Some((scheme, rest)) = raw.split_once("://") else {
        return false;
    };
    if !allowed_schemes
        .iter()
        .any(|allowed| scheme.eq_ignore_ascii_case(allowed))
    {
        return false;
    }
    if rest.is_empty() || rest.contains('@') {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return false;
    }
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((host, port_part)) = after_bracket.split_once(']') else {
            return false;
        };
        if host.is_empty() {
            return false;
        }
        if let Some(port_str) = port_part.strip_prefix(':') {
            return matches!(port_str.parse::<u16>(), Ok(p) if p != 0);
        }
        return port_part.is_empty();
    }
    match authority.rsplit_once(':') {
        Some((host, port_str)) => !host.is_empty() && matches!(port_str.parse::<u16>(), Ok(p) if p != 0),
        None => true,
    }
}

pub(crate) fn validate_relays(relays: &[String]) -> io::Result<()> {
    for value in relays {
        let url: RelayUrl = value.parse().map_err(|_| invalid())?;
        if !valid_relay(&url) {
            return Err(invalid());
        }
    }
    Ok(())
}

fn valid_relay(url: &RelayUrl) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.port() != Some(0)
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.query().is_none()
}

/// MioCube contact hints, shared by portable materials and the native journal.
/// The enclosing format owns route budgets, identity bindings and authorization.
pub mod contact_addr {
    use super::valid_relay;
    use crate::transport_ids;
    use iroh::{EndpointAddr, EndpointId, TransportAddr};
    use iroh_base::CustomAddr;
    use miocube_types::NodeId;
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};
    use std::net::SocketAddr;

    // Both JSON and CBOR use lowercase hex for the public key and custom bytes.
    // Each list is sorted by its wire values, independently of iroh's Ord.
    #[derive(Serialize, Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct ContactAddrWire {
        node: String,
        relays: Vec<String>,
        ips: Vec<String>,
        // (transport ID, opaque payload), including native TCP candidates.
        custom: Vec<(u64, String)>,
    }

    impl TryFrom<&EndpointAddr> for ContactAddrWire {
        type Error = &'static str;

        fn try_from(address: &EndpointAddr) -> Result<Self, Self::Error> {
            let mut wire = Self {
                node: NodeId::from_bytes(*address.id.as_bytes()).to_string(),
                relays: Vec::new(),
                ips: Vec::new(),
                custom: Vec::new(),
            };
            for route in &address.addrs {
                match route {
                    TransportAddr::Relay(url) if valid_relay(url) => {
                        wire.relays.push(url.as_str().to_owned());
                    }
                    TransportAddr::Ip(socket) => {
                        // Socket text cannot preserve IPv6 flow information.
                        if socket.port() == 0
                            || matches!(socket, SocketAddr::V6(v6) if v6.flowinfo() != 0)
                        {
                            return Err("invalid contact socket");
                        }
                        wire.ips.push(socket.to_string());
                    }
                    TransportAddr::Custom(addr) => {
                        if addr.id() == transport_ids::TCP_DATA_TRANSPORT_ID {
                            transport_ids::socket_addr(addr).map_err(|_| "invalid TCP contact")?;
                        }
                        wire.custom.push((addr.id(), hex::encode(addr.data())));
                    }
                    _ => return Err("invalid or unsupported contact route"),
                }
            }
            wire.relays.sort_unstable();
            wire.ips.sort_unstable();
            wire.custom.sort_unstable();
            Ok(wire)
        }
    }

    pub fn serialize<S: Serializer>(
        address: &EndpointAddr,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        ContactAddrWire::try_from(address)
            .map_err(ser::Error::custom)?
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(decoder: D) -> Result<EndpointAddr, D::Error> {
        // A derived struct also accepts positional JSON arrays. Require names.
        struct ContactMap;
        impl<'de> de::Visitor<'de> for ContactMap {
            type Value = ContactAddrWire;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a MioCube contact address map")
            }

            fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                ContactAddrWire::deserialize(de::value::MapAccessDeserializer::new(map))
            }
        }

        let wire = decoder.deserialize_map(ContactMap)?;
        let node: NodeId = wire.node.parse().map_err(de::Error::custom)?;
        let id = EndpointId::from_bytes(node.as_bytes()).map_err(de::Error::custom)?;
        let mut address = EndpointAddr::new(id);
        for relay in &wire.relays {
            let url = relay.parse().map_err(de::Error::custom)?;
            address.addrs.insert(TransportAddr::Relay(url));
        }
        for ip in &wire.ips {
            let socket = ip.parse().map_err(de::Error::custom)?;
            address.addrs.insert(TransportAddr::Ip(socket));
        }
        for (transport, payload) in &wire.custom {
            let bytes = hex::decode(payload).map_err(de::Error::custom)?;
            let addr = CustomAddr::from_parts(*transport, &bytes);
            address.addrs.insert(TransportAddr::Custom(addr));
        }
        // Reject normalization, duplicate routes and noncanonical ordering rather
        // than silently changing the hints or the route count on import.
        if ContactAddrWire::try_from(&address).map_err(de::Error::custom)? != wire {
            return Err(de::Error::custom("noncanonical contact address"));
        }
        Ok(address)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientInvitation {
    pub(crate) version: u32,
    pub(crate) invitation: String,
    #[serde(with = "contact_addr")]
    pub address: EndpointAddr,
    #[serde(
        default,
        serialize_with = "serialize_precode",
        deserialize_with = "deserialize_precode"
    )]
    pub(crate) precode: Option<Zeroizing<String>>,
    pub(crate) bootstrap: BootstrapContact,
}
impl ClientInvitation {
    pub fn new(
        material: [u8; 96],
        address: EndpointAddr,
        mut precode: Option<[u8; 128]>,
        bootstrap: BootstrapContact,
    ) -> io::Result<Self> {
        let value = Self {
            version: 2,
            invitation: hex::encode(material),
            address,
            precode: precode
                .as_ref()
                .map(|bytes| Zeroizing::new(hex::encode(bytes))),
            bootstrap,
        };
        precode.zeroize();
        value.validate()?;
        Ok(value)
    }
    /// Only the application launch adapter accepts the host-specific scheme.
    /// Clipboard, QR and CLI all use text() unchanged.
    pub fn from_launch_link(link: &str) -> io::Result<Self> {
        let link = link.trim();
        let encoded = link
            .strip_prefix(LINK)
            .or_else(|| link.strip_prefix("miocube-onboarding://invite/"))
            .ok_or_else(invalid)?;
        if encoded.len() > MAX_INVITATION_BYTES * 2 - LINK.len() {
            return Err(invalid());
        }
        let canonical = Zeroizing::new(format!("{LINK}{encoded}"));
        Self::decode(canonical.as_bytes())
    }

    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() > MAX_INVITATION_BYTES * 2 {
            return Err(invalid());
        }
        let mut decoded = Zeroizing::new(Vec::new());
        let bytes = if let Some(encoded) = std::str::from_utf8(bytes)
            .ok()
            .map(str::trim)
            .and_then(|s| s.strip_prefix(LINK))
        {
            URL_SAFE_NO_PAD
                .decode_vec(encoded, &mut decoded)
                .map_err(|_| invalid())?;
            decoded.as_slice()
        } else {
            bytes
        };
        if bytes.len() > MAX_INVITATION_BYTES {
            return Err(invalid());
        }
        let value: Self = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        value.validate()?;
        Ok(value)
    }
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        self.validate()?;
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        if bytes.len() > MAX_INVITATION_BYTES {
            return Err(invalid());
        }
        Ok(bytes)
    }
    /// One representation for copying, links and a host's QR encoder. This
    /// method does not create UI or claim every maximum-sized invite fits a QR.
    pub fn text(&self) -> io::Result<String> {
        let bytes = Zeroizing::new(self.encode()?);
        let mut link = String::from(LINK);
        URL_SAFE_NO_PAD.encode_string(bytes.as_slice(), &mut link);
        Ok(link)
    }
    pub fn material_bytes(&self) -> io::Result<[u8; 96]> {
        hex::decode(&self.invitation)
            .map_err(|_| invalid())?
            .try_into()
            .map_err(|_| invalid())
    }
    /// Decode directly into an owner that wipes the precode on drop.
    pub fn precode_bytes(&self) -> io::Result<Option<Zeroizing<[u8; 128]>>> {
        self.precode
            .as_ref()
            .map(|value| {
                let mut bytes = Zeroizing::new([0; 128]);
                hex::decode_to_slice(value.as_bytes(), bytes.as_mut_slice())
                    .map_err(|_| invalid())?;
                Ok(bytes)
            })
            .transpose()
    }
    pub fn anchor(&self) -> io::Result<NetworkAnchor> {
        let bytes = self.material_bytes()?;
        Ok(NetworkAnchor {
            root: VerifyingKey::from_bytes(&bytes[..32].try_into().unwrap())
                .map_err(|_| invalid())?,
            genesis: Hash::from_bytes(bytes[32..64].try_into().unwrap()),
        })
    }
    pub fn contact(&self) -> iroh::EndpointId {
        self.address.id
    }
    pub fn address(&self) -> &EndpointAddr {
        &self.address
    }
    pub fn bootstrap(&self) -> &BootstrapContact {
        &self.bootstrap
    }
    fn validate(&self) -> io::Result<()> {
        let bytes = self.material_bytes()?;
        self.anchor()?;
        let contact = iroh::EndpointId::from_bytes(&bytes[64..].try_into().unwrap())
            .map_err(|_| invalid())?;
        if self.version != 2
            || self.address.id != contact
            || self.address.addrs.len() > MAX_CONTACT_ADDRESSES
            || self
                .precode_bytes()?
                .is_some_and(|code| code[..96] != bytes)
        {
            return Err(invalid());
        }
        self.bootstrap.validate()
    }
}

fn serialize_precode<S>(value: &Option<Zeroizing<String>>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    value.as_deref().serialize(serializer)
}

fn deserialize_precode<'de, D>(deserializer: D) -> Result<Option<Zeroizing<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(|value| value.map(Zeroizing::new))
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid complete invitation")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NODE: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";

    #[derive(Serialize, Deserialize)]
    struct Contact(#[serde(with = "contact_addr")] EndpointAddr);

    #[test]
    fn contact_wire_matches_json_and_canonical_cbor_fixtures() {
        use p2panda_core::cbor::{decode_cbor_strict, encode_cbor};

        let json = r#"{"node":"d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a","relays":["https://r.example/"],"ips":["192.0.2.1:9"],"custom":[[7,"00ff"]]}"#;
        let cbor = b"\xa4\x63ips\x81\x6b192.0.2.1:9\x64node\x78\x40\
            d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a\
            \x66custom\x81\x82\x07\x6400ff\x66relays\x81\x72https://r.example/";
        let address = EndpointAddr::new(NODE.parse().unwrap())
            .with_relay_url("https://r.example/".parse().unwrap())
            .with_ip_addr("192.0.2.1:9".parse().unwrap())
            .with_addrs([iroh::TransportAddr::Custom(
                iroh_base::CustomAddr::from_parts(7, &[0, 255]),
            )]);
        let from_json: Contact = serde_json::from_str(json).unwrap();
        let from_cbor: Contact = decode_cbor_strict(cbor.as_slice()).unwrap();
        assert_eq!(from_json.0, address);
        assert_eq!(from_cbor.0, address);
        assert_eq!(serde_json::to_string(&from_cbor).unwrap(), json);
        assert_eq!(encode_cbor(&from_json).unwrap(), cbor.as_slice());
    }

    #[test]
    fn contact_rejects_ambiguous_or_invalid_hints() {
        let empty = json!({"node": NODE, "relays": [], "ips": [], "custom": []});
        for invalid in [
            json!({"id": NODE, "addrs": [{"Relay": "https://r.example/"}]}),
            json!([NODE, [], [], []]),
            json!({"node": NODE, "relays": [], "ips": []}),
        ] {
            assert!(serde_json::from_value::<Contact>(invalid).is_err());
        }
        for (field, invalid) in [
            ("authority", json!(true)),
            ("node", json!(NODE.to_uppercase())),
            ("node", json!(format!("02{}", "00".repeat(31)))),
            ("relays", json!(["ftp://r.example/"])),
            ("relays", json!(["https://user@r.example/"])),
            ("relays", json!(["https://r.example/?secret"])),
            ("relays", json!(["https://r.example"])),
            ("ips", json!(["localhost:9"])),
            ("ips", json!(["192.0.2.1:0"])),
            ("ips", json!(["[::1]:9", "[::1]:9"])),
            ("ips", json!(["192.0.2.2:9", "192.0.2.10:9"])),
            ("custom", json!([[7, "0g"]])),
            ("custom", json!([[7, "FF"]])),
            (
                "custom",
                json!([[crate::transport_ids::TCP_DATA_TRANSPORT_ID, "01"]]),
            ),
        ] {
            let mut wire = empty.clone();
            wire[field] = invalid;
            assert!(
                serde_json::from_value::<Contact>(wire.clone()).is_err(),
                "{wire}"
            );
        }
    }

    #[test]
    fn invitation_binds_the_contact_key_and_bounds_the_combined_routes() {
        let mut wire = json!({
            "version": 2,
            "invitation": format!("{NODE}{}{NODE}", "00".repeat(32)),
            "address": {
                "node": NODE,
                "relays": ["https://r.example/"],
                "ips": ["[2001:db8::1]:443"],
                "custom": []
            },
            "precode": null,
            "bootstrap": {"relays": []}
        });
        let decode = |value: &serde_json::Value| {
            ClientInvitation::decode(&serde_json::to_vec(value).unwrap())
        };
        let contact = decode(&wire).unwrap();
        assert_eq!(serde_json::to_value(&contact).unwrap(), wire);
        assert_eq!(contact.address().ip_addrs().next().unwrap().port(), 443);
        wire["address"]["node"] = json!(iroh::SecretKey::generate().public().to_string());
        assert!(decode(&wire).is_err());
        wire["address"]["node"] = json!(NODE);
        wire["address"]["custom"] = json!((0..30).map(|id| (id, "01")).collect::<Vec<_>>());
        assert!(decode(&wire).is_ok());
        wire["address"]["custom"]
            .as_array_mut()
            .unwrap()
            .push(json!([30, "01"]));
        assert!(decode(&wire).is_err());
    }

    #[test]
    fn bootstrap_contact_carries_relays_tokens_and_signaling() {
        let contact = BootstrapContact {
            relays: vec![
                BootstrapRelay::new("http://relay.example/"),
                BootstrapRelay::new("https://relay.example/path")
                    .with_auth_token("relay-secret-xyz")
                    .with_data_relay(false),
            ],
            signaling: vec![
                BootstrapSignaling::Mqtt {
                    url: "mqtts://broker.example:8883".into(),
                },
                BootstrapSignaling::Irc {
                    url: "ircs://irc.example:6697".into(),
                },
            ],
        };
        assert!(contact.validate().is_ok());
        assert_eq!(
            contact.relay_urls(),
            vec![
                "http://relay.example/".to_owned(),
                "https://relay.example/path".to_owned(),
            ]
        );
        assert_eq!(
            contact.data_relay_urls(),
            vec!["http://relay.example/".to_owned()]
        );

        // Debug output must redact auth_token.
        let debug_str = format!("{contact:?}");
        assert!(!debug_str.contains("relay-secret-xyz"));
        assert!(debug_str.contains("[REDACTED]"));

        // Serde wire representation is baggage-free and preserves token + signaling.
        let value = serde_json::to_value(&contact).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "relays": [
                    {"url": "http://relay.example/", "data_relay": true},
                    {"url": "https://relay.example/path", "auth_token": "relay-secret-xyz", "data_relay": false}
                ],
                "signaling": [
                    {"kind": "mqtt", "url": "mqtts://broker.example:8883"},
                    {"kind": "irc", "url": "ircs://irc.example:6697"}
                ]
            })
        );
        let decoded: BootstrapContact = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, contact);
        assert!(
            serde_json::from_str::<BootstrapContact>(r#"{"relays":[],"unexpected":[]}"#).is_err()
        );
    }

    #[test]
    fn bootstrap_contact_requires_relays_and_rejects_retired_fields() {
        for field in ["mqtt", "irc", "native_signaling"] {
            let mut wire = json!({"relays": []});
            wire[field] = json!([]);
            assert!(serde_json::from_value::<BootstrapContact>(wire).is_err());
        }
        assert!(serde_json::from_str::<BootstrapContact>(r#"{}"#).is_err());
        // Legacy string-only relay entries are rejected under baggage-free schema.
        assert!(
            serde_json::from_str::<BootstrapContact>(r#"{"relays":["https://relay.example/"]}"#)
                .is_err()
        );
    }

    #[test]
    fn bootstrap_contact_enforces_limits_url_and_token_constraints() {
        let mut contact = BootstrapContact::from_relay_urls(
            (0..16).map(|i| format!("https://relay{i}.example/")),
        );
        assert!(contact.validate().is_ok());
        contact
            .relays
            .push(BootstrapRelay::new("https://relay16.example/"));
        assert!(contact.validate().is_err());
        for invalid in [
            "not a URL",
            "wss://relay.example/",
            "https://user@relay.example/",
            "https://:password@relay.example/",
            "https://relay.example/?query",
            "https://relay.example/#fragment",
        ] {
            let contact = BootstrapContact::from_relay_urls([invalid.to_owned()]);
            assert!(contact.validate().is_err(), "{invalid}");
        }
        for bad_token in ["", "has space", "has\nnewline"] {
            let contact = BootstrapContact {
                relays: vec![
                    BootstrapRelay::new("https://relay.example/").with_auth_token(bad_token),
                ],
                signaling: Vec::new(),
            };
            assert!(contact.validate().is_err(), "{bad_token:?}");
        }
        for bad_signal in [
            BootstrapSignaling::Mqtt {
                url: "https://broker.example/".into(),
            },
            BootstrapSignaling::Mqtt {
                url: "mqtts://user:pass@broker.example:8883".into(),
            },
            BootstrapSignaling::Mqtt {
                url: "mqtts://broker.example:0".into(),
            },
            BootstrapSignaling::Irc {
                url: "mqtt://irc.example:6667".into(),
            },
            BootstrapSignaling::Irc {
                url: "ircs://irc.example:6697?token=bad".into(),
            },
        ] {
            let contact = BootstrapContact {
                relays: Vec::new(),
                signaling: vec![bad_signal.clone()],
            };
            assert!(contact.validate().is_err(), "{bad_signal:?}");
        }
    }

    #[test]
    fn bootstrap_contact_policy_projection_and_invitation_roundtrip() {
        let mut policy = NetworkAccessPolicy::default_official();
        policy.custom_nodes.push(CustomNodeSpec {
            id: "private-relay".into(),
            url: "https://relay.private.example".into(),
            label: Some("Private".into()),
            auth_token: Some(LocalApiSecret::from("priv-tok-42")),
            capabilities: BTreeSet::from([
                CustomNodeCapability::DataRelay,
                CustomNodeCapability::Signaling,
            ]),
        });
        policy.data_relays.insert(
            0,
            DataRelayRule::ExternalRelay {
                url: "https://relay.private.example".into(),
                enabled: true,
            },
        );
        policy.signaling.push(SignalingRule {
            kind: SignalingTransportKind::IrohRelay,
            url: Some("https://signal-only.example".into()),
            enabled: true,
        });

        let bootstrap = BootstrapContact::from_policy(&policy);
        assert!(bootstrap.validate().is_ok());
        assert_eq!(
            bootstrap.relays[0],
            BootstrapRelay {
                url: "https://relay.private.example".into(),
                auth_token: Some("priv-tok-42".into()),
                data_relay: true,
            }
        );
        assert!(bootstrap.relays.iter().any(|r| {
            r.url == "https://signal-only.example" && !r.data_relay && r.auth_token.is_none()
        }));
        assert!(bootstrap.signaling.iter().any(|s| matches!(
            s,
            BootstrapSignaling::Mqtt { url } if url == OFFICIAL_MQTT_SIGNALING_URL
        )));
        assert!(bootstrap.signaling.iter().any(|s| matches!(
            s,
            BootstrapSignaling::Irc { url } if url == OFFICIAL_IRC_SIGNALING_URL
        )));

        let initial_policy = bootstrap.to_initial_policy();
        assert_eq!(initial_policy.validate(), Ok(()));
        assert_eq!(
            initial_policy
                .relay_auth_token("https://relay.private.example/")
                .map(|s| s.as_str()),
            Some("priv-tok-42")
        );

        let contact_id = iroh_base::SecretKey::from_bytes(&[2; 32]).public();
        let mut material = [0; 96];
        material[..32].copy_from_slice(contact_id.as_bytes());
        material[64..].copy_from_slice(contact_id.as_bytes());
        let invitation = ClientInvitation::new(
            material,
            EndpointAddr::new(contact_id),
            None,
            bootstrap.clone(),
        )
        .unwrap();
        let link = invitation.text().unwrap();
        let decoded = ClientInvitation::decode(link.as_bytes()).unwrap();
        assert_eq!(decoded.bootstrap(), &bootstrap);
    }

    #[test]
    fn ordinary_copy_and_qr_use_the_same_portable_link() {
        let contact = iroh_base::SecretKey::from_bytes(&[1; 32]).public();
        let mut material = [0; 96];
        material[..32].copy_from_slice(contact.as_bytes());
        material[64..].copy_from_slice(contact.as_bytes());
        let ordinary = ClientInvitation::new(
            material,
            EndpointAddr::new(contact),
            None,
            BootstrapContact::default(),
        )
        .unwrap();
        let text = ordinary.text().unwrap();
        assert!(text.starts_with(LINK));
        let decoded = ClientInvitation::decode(text.as_bytes()).unwrap();
        assert_eq!(decoded.material_bytes().unwrap(), material);
        assert!(decoded.precode_bytes().unwrap().is_none());
        let launch = text.replacen(LINK, "miocube-onboarding://invite/", 1);
        assert_eq!(
            ClientInvitation::from_launch_link(&launch)
                .unwrap()
                .text()
                .unwrap(),
            text
        );
        assert!(ClientInvitation::from_launch_link("miocube://pair/invalid").is_err());
    }

    #[test]
    fn precode_retains_hex_wire_format_and_rejects_malformed_hex() {
        let contact = iroh_base::SecretKey::from_bytes(&[1; 32]).public();
        let mut material = [0; 96];
        material[..32].copy_from_slice(contact.as_bytes());
        material[64..].copy_from_slice(contact.as_bytes());
        let mut precode = [42; 128];
        precode[..96].copy_from_slice(&material);
        let invitation = ClientInvitation::new(
            material,
            EndpointAddr::new(contact),
            Some(precode),
            BootstrapContact::default(),
        )
        .unwrap();

        let link = invitation.text().unwrap();
        let decoded = ClientInvitation::decode(link.as_bytes()).unwrap();
        assert_eq!(
            decoded.precode_bytes().unwrap().unwrap().as_slice(),
            &precode
        );

        let mut json = serde_json::to_value(&invitation).unwrap();
        assert_eq!(
            json["precode"].as_str(),
            Some(hex::encode(precode).as_str())
        );
        for malformed in ["ff".to_owned(), format!("{}xx", "ff".repeat(127))] {
            json["precode"] = malformed.into();
            assert!(ClientInvitation::decode(&serde_json::to_vec(&json).unwrap()).is_err());
        }
    }
}

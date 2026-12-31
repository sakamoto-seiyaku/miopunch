//! Shared DTOs and validation rules for network access policy, custom node probing,
//! local network preferences, and daily collaboration sub-preferences.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{VerifyingKeyId, host_ipc::LocalApiSecret};

pub const OFFICIAL_HTTPS_OBSERVER_URL: &str = "https://observe.jasper1024.com";
pub const OFFICIAL_HTTPS_OBSERVER_DEFAULT_PATH: &str = "/observe.txt";
pub const OFFICIAL_IROH_RELAY_URL: &str = "https://relay.n0.iroh.link";
pub const OFFICIAL_IROH_REGIONAL_RELAY_URLS: [&str; 4] = [
    "https://aps1-1.relay.n0.iroh.link.",
    "https://euc1-1.relay.n0.iroh.link.",
    "https://use1-1.relay.n0.iroh.link.",
    "https://usw1-1.relay.n0.iroh.link.",
];
pub const OFFICIAL_CLOUDFLARE_STUN_URL: &str = "stun://stun.cloudflare.com:3478";
pub const OFFICIAL_MIWIFI_STUN_URL: &str = "stun://stun.miwifi.com:3478";
pub const OFFICIAL_BILIBILI_STUN_URL: &str = "stun://stun.chat.bilibili.com:3478";
pub const OFFICIAL_MQTT_SIGNALING_URL: &str = "mqtts://broker.emqx.io:8883";
pub const OFFICIAL_IRC_SIGNALING_URL: &str = "ircs://irc.ergo.chat:6697";

fn trim_relay_url_for_compare(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    let lower = trimmed.to_ascii_lowercase();
    lower.strip_suffix('.').unwrap_or(&lower).to_owned()
}

/// Returns `true` when `raw` is the logical official Iroh relay pool handle
/// (`https://relay.n0.iroh.link`).
pub fn is_official_iroh_relay_handle(raw: &str) -> bool {
    trim_relay_url_for_compare(raw) == OFFICIAL_IROH_RELAY_URL
}

/// Returns `true` when `raw` is either [`OFFICIAL_IROH_RELAY_URL`] or one of the
/// upstream official Number0 regional production relay servers.
pub fn is_official_iroh_relay_url(raw: &str) -> bool {
    let candidate = trim_relay_url_for_compare(raw);
    if candidate == OFFICIAL_IROH_RELAY_URL {
        return true;
    }
    OFFICIAL_IROH_REGIONAL_RELAY_URLS
        .iter()
        .any(|regional| trim_relay_url_for_compare(regional) == candidate)
}

pub const MAX_CUSTOM_NODES: usize = 32;
pub const MAX_POLICY_RULES_PER_TABLE: usize = 64;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomNodeCapability {
    DataRelay,
    Signaling,
    Observation,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomNodeSpec {
    pub id: String,
    /// Canonical query-free URL (`?token=...` must be stripped into `auth_token`).
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_token: Option<LocalApiSecret>,
    pub capabilities: BTreeSet<CustomNodeCapability>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DataRelayRule {
    /// Standard formal member promoted to top-priority relay peer.
    PreferredPeer {
        peer: VerifyingKeyId,
        enabled: bool,
    },
    /// Official or custom `iroh-relay` URL/ID.
    ExternalRelay {
        url: String,
        enabled: bool,
    },
    /// Opportunistic member-assisted relay fallback across any capable formal member.
    MemberOpportunistic {
        enabled: bool,
    },
}

impl DataRelayRule {
    pub fn is_enabled(&self) -> bool {
        match self {
            Self::PreferredPeer { enabled, .. }
            | Self::ExternalRelay { enabled, .. }
            | Self::MemberOpportunistic { enabled } => *enabled,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalingTransportKind {
    IrohRelay,
    MemberRelay,
    Mqtt,
    Irc,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignalingRule {
    pub kind: SignalingTransportKind,
    /// Target URL for `IrohRelay` / `Mqtt` / `Irc`, or empty for `MemberRelay`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationTransportKind {
    HttpsObserve,
    IrohQad,
    Stun,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationRule {
    pub kind: ObservationTransportKind,
    pub url: String,
    pub enabled: bool,
}

/// Network-wide access policy governed exclusively by Genesis custody.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkAccessPolicy {
    pub revision: u64,
    pub updated_at_ms: u64,
    #[serde(default)]
    pub custom_nodes: Vec<CustomNodeSpec>,
    pub data_relays: Vec<DataRelayRule>,
    pub signaling: Vec<SignalingRule>,
    pub observation: Vec<ObservationRule>,
}

impl Default for NetworkAccessPolicy {
    fn default() -> Self {
        Self::default_official()
    }
}

impl NetworkAccessPolicy {
    pub fn default_official() -> Self {
        Self {
            revision: 0,
            updated_at_ms: 0,
            custom_nodes: Vec::new(),
            data_relays: vec![
                DataRelayRule::ExternalRelay {
                    url: OFFICIAL_IROH_RELAY_URL.to_owned(),
                    enabled: true,
                },
                DataRelayRule::MemberOpportunistic { enabled: true },
            ],
            signaling: vec![
                SignalingRule {
                    kind: SignalingTransportKind::IrohRelay,
                    url: Some(OFFICIAL_IROH_RELAY_URL.to_owned()),
                    enabled: true,
                },
                SignalingRule {
                    kind: SignalingTransportKind::MemberRelay,
                    url: None,
                    enabled: true,
                },
                SignalingRule {
                    kind: SignalingTransportKind::Mqtt,
                    url: Some(OFFICIAL_MQTT_SIGNALING_URL.to_owned()),
                    enabled: true,
                },
                SignalingRule {
                    kind: SignalingTransportKind::Irc,
                    url: Some(OFFICIAL_IRC_SIGNALING_URL.to_owned()),
                    enabled: true,
                },
            ],
            observation: vec![
                ObservationRule {
                    kind: ObservationTransportKind::HttpsObserve,
                    url: OFFICIAL_HTTPS_OBSERVER_URL.to_owned(),
                    enabled: true,
                },
                ObservationRule {
                    kind: ObservationTransportKind::IrohQad,
                    url: OFFICIAL_IROH_RELAY_URL.to_owned(),
                    enabled: true,
                },
                ObservationRule {
                    kind: ObservationTransportKind::Stun,
                    url: OFFICIAL_CLOUDFLARE_STUN_URL.to_owned(),
                    enabled: true,
                },
                ObservationRule {
                    kind: ObservationTransportKind::Stun,
                    url: OFFICIAL_MIWIFI_STUN_URL.to_owned(),
                    enabled: true,
                },
                ObservationRule {
                    kind: ObservationTransportKind::Stun,
                    url: OFFICIAL_BILIBILI_STUN_URL.to_owned(),
                    enabled: true,
                },
            ],
        }
    }

    pub fn validate(&self) -> Result<(), NetworkPolicyValidationError> {
        if self.custom_nodes.len() > MAX_CUSTOM_NODES {
            return Err(NetworkPolicyValidationError::TooManyCustomNodes);
        }
        if self.data_relays.len() > MAX_POLICY_RULES_PER_TABLE
            || self.signaling.len() > MAX_POLICY_RULES_PER_TABLE
            || self.observation.len() > MAX_POLICY_RULES_PER_TABLE
        {
            return Err(NetworkPolicyValidationError::TooManyRules);
        }
        if !self.signaling.iter().any(|rule| rule.enabled) {
            return Err(NetworkPolicyValidationError::AllSignalingDisabled);
        }
        let mut seen_ids = BTreeSet::new();
        for node in &self.custom_nodes {
            if node.id.trim().is_empty() || !seen_ids.insert(node.id.as_str()) {
                return Err(NetworkPolicyValidationError::DuplicateOrEmptyNodeId);
            }
            let trimmed_url = node.url.trim();
            if trimmed_url.is_empty()
                || trimmed_url.contains('?')
                || trimmed_url.contains('#')
                || trimmed_url.contains('@')
                || trimmed_url.chars().any(char::is_whitespace)
            {
                return Err(NetworkPolicyValidationError::InvalidNodeUrl);
            }
            if node
                .auth_token
                .as_ref()
                .is_some_and(|tok| tok.as_str().trim().is_empty())
            {
                return Err(NetworkPolicyValidationError::EmptyAuthToken);
            }
        }
        let is_valid_rule_ref = |raw: &str, allow_stun_colon: bool| -> bool {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.contains('?')
                || trimmed.contains('#')
                || trimmed.contains('@')
                || trimmed.chars().any(char::is_whitespace)
            {
                return false;
            }
            if trimmed.contains("://")
                || (allow_stun_colon && trimmed.to_ascii_lowercase().starts_with("stun:"))
            {
                true
            } else {
                seen_ids.contains(trimmed)
            }
        };
        for rule in &self.data_relays {
            if let DataRelayRule::ExternalRelay { url, .. } = rule
                && !is_valid_rule_ref(url, false)
            {
                return Err(NetworkPolicyValidationError::InvalidRuleUrl);
            }
        }
        let mut any_valid_enabled_signaling = false;
        for rule in &self.signaling {
            match rule.kind {
                SignalingTransportKind::MemberRelay => {
                    if rule.url.is_some() {
                        return Err(NetworkPolicyValidationError::InvalidRuleUrl);
                    }
                    if rule.enabled {
                        any_valid_enabled_signaling = true;
                    }
                }
                SignalingTransportKind::IrohRelay
                | SignalingTransportKind::Mqtt
                | SignalingTransportKind::Irc => {
                    let Some(url) = &rule.url else {
                        return Err(NetworkPolicyValidationError::InvalidRuleUrl);
                    };
                    if !is_valid_rule_ref(url, false) {
                        return Err(NetworkPolicyValidationError::InvalidRuleUrl);
                    }
                    if rule.enabled {
                        any_valid_enabled_signaling = true;
                    }
                }
            }
        }
        if !any_valid_enabled_signaling {
            return Err(NetworkPolicyValidationError::AllSignalingDisabled);
        }
        for rule in &self.observation {
            if !is_valid_rule_ref(&rule.url, rule.kind == ObservationTransportKind::Stun) {
                return Err(NetworkPolicyValidationError::InvalidRuleUrl);
            }
        }
        Ok(())
    }

    /// Lookup configured auth token for a relay URL if defined on a custom node.
    pub fn relay_auth_token(&self, url: &str) -> Option<&LocalApiSecret> {
        let canonical = strip_trailing_slash(url);
        self.custom_nodes.iter().find_map(|node| {
            (strip_trailing_slash(&node.url).eq_ignore_ascii_case(canonical))
                .then_some(node.auth_token.as_ref())
                .flatten()
        })
    }
}

fn strip_trailing_slash(url: &str) -> &str {
    url.trim().trim_end_matches('/')
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum NetworkPolicyValidationError {
    #[error("custom nodes exceed maximum limit")]
    TooManyCustomNodes,
    #[error("policy table rules exceed maximum limit")]
    TooManyRules,
    #[error("at least one signaling channel must remain enabled")]
    AllSignalingDisabled,
    #[error("custom node id must be non-empty and unique")]
    DuplicateOrEmptyNodeId,
    #[error("custom node url must be query-free and fragment-free")]
    InvalidNodeUrl,
    #[error("rule url is missing or contains forbidden query/fragment")]
    InvalidRuleUrl,
    #[error("auth token must not be whitespace-only when present")]
    EmptyAuthToken,
}

/// Extract optional `?token=...` query parameter from user input and return `(clean_url, token)`.
pub fn split_url_and_token(raw_input: &str) -> Result<(String, Option<LocalApiSecret>), String> {
    let trimmed = raw_input.trim();
    if trimmed.is_empty() {
        return Err("URL 不能为空".to_owned());
    }
    if trimmed.contains('#') {
        return Err("URL 不允许携带 # 片段".to_owned());
    }
    let (base, query_opt) = match trimmed.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (trimmed, None),
    };
    let (scheme_lower, rest) = if let Some((scheme, rest)) = base.split_once("://") {
        (scheme.to_ascii_lowercase(), rest)
    } else if let Some(rest) = base
        .strip_prefix("stun:")
        .or_else(|| base.strip_prefix("STUN:"))
    {
        ("stun".to_owned(), rest)
    } else {
        return Err(
            "URL 必须包含协议头（如 https://、stun://、mqtts://、wss://、ircs://）".to_owned(),
        );
    };
    if !matches!(
        scheme_lower.as_str(),
        "http" | "https" | "stun" | "mqtt" | "mqtts" | "ws" | "wss" | "irc" | "ircs"
    ) {
        return Err(format!("不支持的协议头: {scheme_lower}"));
    }
    if rest.trim().is_empty()
        || rest.contains('@')
        || rest.chars().any(char::is_whitespace)
    {
        return Err("URL 主机无效或包含内联凭据".to_owned());
    }
    let mut extracted_token = None;
    if let Some(query) = query_opt
        && !query.is_empty()
    {
        for pair in query.split('&') {
            let Some((k, v)) = pair.split_once('=') else {
                return Err("URL 查询参数仅支持 ?token=...".to_owned());
            };
            if k.eq_ignore_ascii_case("token") {
                let decoded = percent_decode_query_value(v.trim())?;
                if decoded.trim().is_empty() {
                    return Err("URL 中的 token 不能为空".to_owned());
                }
                extracted_token = Some(LocalApiSecret::from(decoded));
            } else {
                return Err(format!("不支持的 URL 查询参数: {k}"));
            }
        }
    }
    let normalized_base = format!(
        "{scheme_lower}://{}",
        rest.trim_end_matches('/')
    );
    Ok((normalized_base, extracted_token))
}

fn percent_decode_query_value(raw: &str) -> Result<String, String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            if idx + 2 >= bytes.len() {
                return Err("URL token 包含无效的百分号编码".to_owned());
            }
            let hi = (bytes[idx + 1] as char)
                .to_digit(16)
                .ok_or_else(|| "URL token 包含无效的百分号编码".to_owned())?;
            let lo = (bytes[idx + 2] as char)
                .to_digit(16)
                .ok_or_else(|| "URL token 包含无效的百分号编码".to_owned())?;
            out.push(((hi << 4) | lo) as u8);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "URL token 编码不是有效的 UTF-8".to_owned())
}

/// Redacted UI / CLI projection of `NetworkAccessPolicy` (never exposes raw `auth_token` strings
/// to read-only UI snapshots; indicates `has_auth_token: bool` per custom node).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedactedCustomNodeDto {
    pub id: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub has_auth_token: bool,
    pub capabilities: BTreeSet<CustomNodeCapability>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkPolicySnapshotDto {
    pub revision: u64,
    pub updated_at_ms: u64,
    pub editable_by_local: bool,
    pub custom_nodes: Vec<RedactedCustomNodeDto>,
    pub data_relays: Vec<DataRelayRule>,
    pub signaling: Vec<SignalingRule>,
    pub observation: Vec<ObservationRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_auth_error: Option<String>,
}

impl NetworkPolicySnapshotDto {
    pub fn from_policy(policy: &NetworkAccessPolicy, editable_by_local: bool) -> Self {
        Self {
            revision: policy.revision,
            updated_at_ms: policy.updated_at_ms,
            editable_by_local,
            custom_nodes: policy
                .custom_nodes
                .iter()
                .map(|node| RedactedCustomNodeDto {
                    id: node.id.clone(),
                    url: node.url.clone(),
                    label: node.label.clone(),
                    has_auth_token: node.auth_token.is_some(),
                    capabilities: node.capabilities.clone(),
                })
                .collect(),
            data_relays: policy.data_relays.clone(),
            signaling: policy.signaling.clone(),
            observation: policy.observation.clone(),
            relay_auth_error: None,
        }
    }
}

/// Local egress routing strategy when a third-party system VPN/TUN interface is active.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalEgressMode {
    /// Prefer physical network interfaces and bypass system VPN/TUN routes when available.
    #[default]
    PhysicalPreferred,
    /// Strictly follow the system routing table (including any active VPN/TUN tunnel).
    StrictSystemTunnel,
}

impl LocalEgressMode {
    pub fn prefers_physical_uplink(self) -> bool {
        matches!(self, Self::PhysicalPreferred)
    }
}

/// Device-local network settings (never synced across the network).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LocalNetworkPrefs {
    /// Optional fixed local listen port applied simultaneously to UDP and TCP.
    /// `None` (or `Some(0)` normalized to `None`) uses ephemeral OS ports.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listen_port: Option<u16>,
    /// Pause acting as a member data-relay hop when the local default route is metered.
    pub pause_member_relay_on_metered: bool,
    /// Local egress preference when a third-party system VPN/TUN interface is present.
    #[serde(default)]
    pub egress_mode: LocalEgressMode,
}

impl Default for LocalNetworkPrefs {
    fn default() -> Self {
        Self {
            listen_port: None,
            pause_member_relay_on_metered: true,
            egress_mode: LocalEgressMode::PhysicalPreferred,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayAuthProbeOutcome {
    Authenticated,
    OpenNoTokenRequired,
    AuthDenied,
    Unreachable,
    NotIrohRelay,
}

/// Concurrent capability probe report returned by `ProbeCustomNode`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomNodeProbeResult {
    pub canonical_url: String,
    pub token_supplied: bool,
    pub detected_capabilities: BTreeSet<CustomNodeCapability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_auth: Option<RelayAuthProbeOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_addr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Device-local sub-preferences for daily collaboration services.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DailyServiceSubprefsDto {
    pub clipboard_allow_images: bool,
    pub notification_sound_enabled: bool,
    pub desktop_input_sync_lock_screen: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub autostart_enabled: Option<bool>,
}

impl Default for DailyServiceSubprefsDto {
    fn default() -> Self {
        Self {
            clipboard_allow_images: true,
            notification_sound_enabled: true,
            desktop_input_sync_lock_screen: false,
            autostart_enabled: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_official_policy_validates_and_blocks_all_off_signaling() {
        let mut policy = NetworkAccessPolicy::default_official();
        assert_eq!(policy.validate(), Ok(()));
        for rule in &mut policy.signaling {
            rule.enabled = false;
        }
        assert_eq!(
            policy.validate(),
            Err(NetworkPolicyValidationError::AllSignalingDisabled)
        );
    }

    #[test]
    fn split_url_and_token_strips_token_and_redacts_debug() {
        let (clean, token) =
            split_url_and_token("HTTPS://relay.example.com/?token=my-secret-123").unwrap();
        assert_eq!(clean, "https://relay.example.com");
        let secret = token.expect("token extracted");
        assert_eq!(secret.as_str(), "my-secret-123");
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
    }

    #[test]
    fn local_network_prefs_legacy_json_defaults_egress_mode_and_round_trips() {
        let legacy = r#"{"listen_port":null,"pause_member_relay_on_metered":true}"#;
        let decoded: LocalNetworkPrefs = serde_json::from_str(legacy).unwrap();
        assert_eq!(decoded.listen_port, None);
        assert!(decoded.pause_member_relay_on_metered);
        assert_eq!(decoded.egress_mode, LocalEgressMode::PhysicalPreferred);
        assert!(decoded.egress_mode.prefers_physical_uplink());
        assert_eq!(decoded, LocalNetworkPrefs::default());

        let encoded = serde_json::to_string(&decoded).unwrap();
        let reparsed: LocalNetworkPrefs = serde_json::from_str(&encoded).unwrap();
        assert_eq!(reparsed, decoded);

        let strict = LocalNetworkPrefs {
            listen_port: Some(41641),
            pause_member_relay_on_metered: false,
            egress_mode: LocalEgressMode::StrictSystemTunnel,
        };
        assert!(!strict.egress_mode.prefers_physical_uplink());
        let strict_json = serde_json::to_value(strict).unwrap();
        assert_eq!(strict_json["egress_mode"], "strict_system_tunnel");
        assert_eq!(
            serde_json::from_value::<LocalNetworkPrefs>(strict_json).unwrap(),
            strict
        );
    }
}

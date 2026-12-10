//! Configuration handling shared by the browser runtime and native unit tests.

use std::collections::BTreeSet;

use iroh::RelayUrl;
use serde::{Deserialize, Serialize};

/// Match native purpose names. Signaling is restricted contact, not a data path.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub(crate) enum ResourceUse {
    Observation,
    Lookup,
    Signaling,
    DataRelay,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ResourcePermissions {
    /// None selects the typed browser defaults, Some([]) selects no facilities.
    pub(crate) replacement: Option<Vec<Resource>>,
    pub(crate) disabled: BTreeSet<(String, ResourceUse)>,
    pub(crate) disabled_uses: BTreeSet<ResourceUse>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Resource {
    pub(crate) url: String,
    pub(crate) uses: BTreeSet<ResourceUse>,
    #[serde(default)]
    limitation: String,
}

impl ResourcePermissions {
    pub(crate) fn enabled(&self, usage: ResourceUse) -> bool {
        !self.disabled_uses.contains(&usage)
    }

    pub(crate) fn denied(&self, origin: &str, usage: ResourceUse) -> bool {
        self.disabled
            .iter()
            .any(|(url, purpose)| *purpose == usage && (url == origin || same_origin(url, origin)))
    }

    /// The implicit grant is supplied only by the owning typed configuration
    /// (relay list, trusted signaling mapping, or explicit ICE profile).
    pub(crate) fn allows(
        &self,
        url: &str,
        usage: ResourceUse,
        implicit_grant: bool,
        legacy_denies: &[String],
    ) -> bool {
        self.enabled(usage)
            && resource_origin(url).is_some()
            && !self.denied(url, usage)
            && !legacy_denies.iter().any(|denied| same_origin(denied, url))
            && self
                .replacement
                .as_ref()
                .map_or(implicit_grant, |resources| {
                    resources
                        .iter()
                        .any(|item| item.uses.contains(&usage) && same_origin(&item.url, url))
                })
    }

    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if self.replacement.as_ref().is_some_and(|resources| {
            resources.len() > 64
                || resources
                    .iter()
                    .any(|item| resource_origin(&item.url).is_none())
        }) || self.disabled.len() > 64
        {
            return Err("invalid or too many browser resource permissions");
        }
        Ok(())
    }
}

pub(crate) fn effective_relays(
    permissions: &ResourcePermissions,
    configured: &[String],
    disabled: &[String],
) -> Result<Vec<RelayUrl>, &'static str> {
    if disabled.len() > 64 {
        return Err("too many disabled relay resources");
    }
    let mut relays = Vec::new();
    if let Some(replacement) = &permissions.replacement {
        for item in replacement
            .iter()
            .filter(|item| item.uses.contains(&ResourceUse::DataRelay))
        {
            let url: RelayUrl = item.url.parse().map_err(|_| "invalid relay origin")?;
            if matches!(url.scheme(), "http" | "https")
                && permissions.allows(&item.url, ResourceUse::DataRelay, false, disabled)
            {
                relays.push(url);
            }
        }
    } else {
        for value in configured {
            if !resource_origin(value)
                .is_some_and(|(scheme, _, _)| matches!(scheme.as_str(), "http" | "https"))
            {
                return Err("invalid relay origin");
            }
            if permissions.allows(value, ResourceUse::DataRelay, true, disabled) {
                relays.push(value.parse().map_err(|_| "invalid relay origin")?);
            }
        }
    }
    // Both invitation creation and portable backup export use this contract.
    miocube_core::client_invitation::BootstrapContact {
        relays: relays.iter().map(ToString::to_string).collect(),
        ..Default::default()
    }
    .validate()
    .map_err(|_| "invalid or too many effective relay resources for a bootstrap contact")?;
    Ok(relays)
}

#[cfg(any(feature = "rtc-probe", test))]
pub(crate) fn effective_ice_profile(
    mut profile: miocube_core::rtc_ice_profile::RtcIceProfile,
    permissions: &ResourcePermissions,
    disabled: &[String],
) -> std::io::Result<Option<miocube_core::rtc_ice_profile::RtcIceProfile>> {
    profile.validate()?;
    profile
        .stun_servers
        .retain(|url| permissions.allows(url, ResourceUse::Observation, true, disabled));
    if profile.stun_servers.is_empty() && !profile.candidate_addresses.is_empty() {
        // A restricted publication profile requires at least one observer.
        // Do not widen its candidate policy to keep RTC running.
        return Ok(None);
    }
    Ok(Some(profile))
}

pub(crate) fn same_origin(left: &str, right: &str) -> bool {
    resource_origin(left).is_some_and(|left| resource_origin(right).as_ref() == Some(&left))
}

/// The path/query, DNS absolute-name spelling and explicit default port do
/// not distinguish permission scopes. Reject credentials rather than trim them.
fn resource_origin(value: &str) -> Option<(String, String, Option<u16>)> {
    let stun;
    let value = if let Some((scheme, authority)) = value.split_once(':')
        && scheme.eq_ignore_ascii_case("stun")
        && !authority.starts_with("//")
    {
        stun = format!("stun://{authority}");
        &stun
    } else {
        value
    };
    let url = value.parse::<RelayUrl>().ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let scheme = url.scheme();
    let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let port = url.port_or_known_default().or(match scheme {
        "mqtt" => Some(1883),
        "mqtts" => Some(8883),
        "irc" => Some(6667),
        "ircs" => Some(6697),
        "stun" | "stun+tcp" => Some(3478),
        _ => None,
    });
    Some((scheme.to_owned(), host, port))
}

// Only stored node material is migrated. New input is deserialized directly
// with ChannelPolicy's deny_unknown_fields.
pub(crate) fn decode_saved_configuration<'de, D, T>(decoder: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    Option::<serde_json::Value>::deserialize(decoder)?
        .map(|mut resources| {
            retire_configuration_fields(&mut resources);
            serde_json::from_value(resources).map_err(serde::de::Error::custom)
        })
        .transpose()
}

pub(crate) fn retire_saved_channel_fields(node: &mut serde_json::Value) {
    if let Some(resources) = node.get_mut("resources") {
        retire_configuration_fields(resources);
    }
    if let Some(inactive) = node
        .get_mut("migration")
        .and_then(|migration| migration.get_mut("inactive"))
    {
        retire_saved_channel_fields(inactive);
    }
}

pub(crate) fn retire_configuration_fields(configuration: &mut serde_json::Value) {
    if let Some(policy) = configuration
        .get_mut("business_channel")
        .and_then(serde_json::Value::as_object_mut)
    {
        policy.remove("channel_bytes");
        policy.remove("node_bytes_per_direction");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miocube_core::{business_channel::ChannelContext, forwarding::ChannelPolicy};

    #[test]
    fn resources_are_authorized_per_use_and_explicit_replacement_never_falls_back() {
        use ResourceUse::*;
        let relay = "https://relay.example/";
        let policy: ResourcePermissions = serde_json::from_value(serde_json::json!({
            "replacement": [
                {"url": relay, "uses": ["DataRelay"]},
                {"url": "wss://contact.example/mqtt", "uses": ["Signaling"]}
            ]
        }))
        .unwrap();
        assert!(policy.allows(relay, DataRelay, false, &[]));
        for usage in [Observation, Lookup, Signaling] {
            assert!(!policy.allows(relay, usage, true, &[]));
        }
        assert!(policy.allows("wss://contact.example/alternate", Signaling, false, &[]));
        assert!(!policy.allows("wss://contact.example/", DataRelay, true, &[]));
        assert!(!policy.allows("https://hint.example/", DataRelay, true, &[]));
        assert!(
            !ResourcePermissions {
                replacement: Some(vec![]),
                ..Default::default()
            }
            .allows(relay, DataRelay, true, &[])
        );
        assert!(!ResourcePermissions::default().allows(relay, DataRelay, false, &[]));
    }

    #[test]
    fn purpose_denials_cover_origin_aliases_without_disabling_other_uses() {
        use ResourceUse::*;
        let policy = ResourcePermissions {
            disabled: [
                ("https://relay.example.:443/old".into(), Observation),
                ("mqtts://contact.example:8883/".into(), Signaling),
                ("stun:192.0.2.1:3478".into(), Observation),
            ]
            .into(),
            disabled_uses: [Lookup].into(),
            ..Default::default()
        };
        assert!(!policy.allows("https://RELAY.example/new", Observation, true, &[]));
        assert!(policy.allows("https://relay.example/", DataRelay, true, &[]));
        assert!(!policy.allows("https://relay.example/", Lookup, true, &[]));
        assert!(!policy.allows("mqtts://contact.example/", Signaling, true, &[]));
        assert!(!policy.allows("stun://192.0.2.1/", Observation, true, &[]));
        assert!(!policy.allows("https://user@relay.example/", DataRelay, true, &[]));
        assert!(!policy.allows(
            "https://relay.example/",
            DataRelay,
            true,
            &["https://relay.example./".into()]
        ));
    }

    #[test]
    fn channel_defaults_override_and_invalid_zero() {
        let default: ChannelPolicy = serde_json::from_str("{}").unwrap();
        assert_eq!(default.recovery_ms, 60_000);
        let policy: ChannelPolicy = serde_json::from_str(r#"{"recovery_ms":1234}"#).unwrap();
        assert_eq!(
            ChannelContext::new(policy).unwrap().policy.recovery_ms,
            1234
        );
        let zero: ChannelPolicy = serde_json::from_str(r#"{"recovery_ms":0}"#).unwrap();
        assert!(ChannelContext::new(zero).is_err());
        assert!(serde_json::from_str::<ChannelPolicy>(r#"{"recovery_ms":-1}"#).is_err());
    }

    #[test]
    fn new_policy_rejects_retired_fields() {
        for field in ["channel_bytes", "node_bytes_per_direction"] {
            let value = format!(r#"{{"{field}":1}}"#);
            assert!(serde_json::from_str::<ChannelPolicy>(&value).is_err());
        }
    }

    #[test]
    fn stored_node_migration_preserves_other_configuration() {
        let mut node = serde_json::json!({"resources":{"business_channel":{
            "recovery_ms":4321,"channel_bytes":10,"node_bytes_per_direction":20
        }},"migration":{"inactive":{"resources":{"business_channel":{
            "channel_bytes":3,"recovery_ms":5000
        }}}}});
        retire_saved_channel_fields(&mut node);
        assert_eq!(
            node["resources"]["business_channel"],
            serde_json::json!({"recovery_ms":4321})
        );
        assert_eq!(
            node["migration"]["inactive"]["resources"]["business_channel"],
            serde_json::json!({"recovery_ms":5000})
        );
    }

    #[test]
    fn legacy_paused_replacement_snapshot_decodes_both_retired_fields() {
        use miocube_core::{management_auth::NetworkAnchor, node_backup::ReplacementPackage};
        use p2panda_core::{Hash, SigningKey};

        #[derive(Deserialize)]
        struct Snapshot {
            #[serde(default, deserialize_with = "decode_saved_configuration")]
            resources: Option<SavedResources>,
            replacement_source: Pause,
        }
        #[derive(Deserialize)]
        struct SavedResources {
            business_channel: ChannelPolicy,
        }
        #[derive(Deserialize)]
        struct Pause {
            package: ReplacementPackage,
        }
        let package = ReplacementPackage {
            version: 1,
            id: Hash::from_bytes([1; 32]),
            identity: SigningKey::from_bytes(&[2; 32]).verifying_key(),
            network: NetworkAnchor {
                root: SigningKey::from_bytes(&[3; 32]).verifying_key(),
                genesis: Hash::from_bytes([4; 32]),
            },
        };
        let raw = serde_json::json!({
            "resources": {"business_channel": {
                "recovery_ms": 4321, "channel_bytes": 10, "node_bytes_per_direction": 20
            }},
            "replacement_source": {"package": package}
        }).to_string();
        let saved: Snapshot = serde_json::from_str(&raw).unwrap();
        assert_eq!(saved.resources.unwrap().business_channel.recovery_ms, 4321);
        assert_eq!(saved.replacement_source.package, package);
    }

    #[test]
    fn effective_replacement_relays_must_fit_the_bootstrap_contact() {
        let mut policy = ResourcePermissions {
            replacement: Some(
                (0..17)
                    .map(|id| Resource {
                        url: format!("https://relay{id}.example/"),
                        uses: [ResourceUse::DataRelay].into(),
                        limitation: String::new(),
                    })
                    .collect(),
            ),
            ..Default::default()
        };
        assert!(effective_relays(&policy, &[], &[]).is_err());
        policy
            .disabled
            .insert(("https://relay16.example/".into(), ResourceUse::DataRelay));
        assert_eq!(effective_relays(&policy, &[], &[]).unwrap().len(), 16);
    }

    #[test]
    fn denied_observers_leave_relays_and_only_supported_ice_profiles_enabled() {
        let first = "stun:192.0.2.1:3478".to_owned();
        let second = "stun:192.0.2.2:3478".to_owned();
        let mut policy = ResourcePermissions::default();
        let mut profile = miocube_core::rtc_ice_profile::RtcIceProfile {
            stun_servers: vec![first, second.clone()],
            candidate_addresses: vec!["192.0.2.3".parse().unwrap()],
            ..Default::default()
        };
        let legacy_denies = ["STUN:192.0.2.1:3478".into()];
        let effective = effective_ice_profile(profile.clone(), &policy, &legacy_denies)
            .unwrap()
            .unwrap();
        assert_eq!(effective.stun_servers, [second]);
        assert_eq!(effective.candidate_addresses, profile.candidate_addresses);

        policy.disabled_uses.insert(ResourceUse::Observation);
        assert!(
            effective_ice_profile(profile.clone(), &policy, &[])
                .unwrap()
                .is_none()
        );
        assert_eq!(
            effective_relays(&policy, &["https://relay.example/".into()], &[])
                .unwrap()
                .len(),
            1
        );
        profile.candidate_addresses.clear();
        assert!(
            effective_ice_profile(profile, &policy, &[])
                .unwrap()
                .unwrap()
                .stun_servers
                .is_empty()
        );
    }
}

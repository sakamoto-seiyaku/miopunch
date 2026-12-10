//! Startup resource configuration. Candidate provenance never grants permission.

#[cfg(test)]
#[path = "resource_permission_tests.rs"]
mod resource_permission_tests;

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU16;
use std::path::Path;
use std::time::{Duration, Instant};

use iroh::{RelayConfig, RelayMap, RelayUrl};
use p2panda_core::{Signature, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub enum ResourceUse {
    Observation,
    Lookup,
    Signaling,
    DataRelay,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Resource {
    pub url: String,
    pub uses: BTreeSet<ResourceUse>,
    pub limitation: String,
}

/// Disabled skips discovery. Passive listens only. Active also advertises this
/// node's identity and addresses on the local network.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum LanDiscovery {
    #[default]
    Disabled,
    Passive,
    Active,
}

/// Local gateway consent, independent of public facilities and data relay.
/// NAT-PMP is the protocol validated by the native mapping integration.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum PortMapping {
    /// Preserve the absence of gateway probes when omitted from a saved profile.
    #[default]
    Disabled,
    NatPmp,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ResourceTable {
    pub revision: u64,
    pub resources: Vec<Resource>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ResourceConfig {
    pub defaults: ResourceTable,
    /// None uses defaults; Some (including empty) replaces them entirely.
    pub replacement: Option<Vec<Resource>>,
    pub disabled: BTreeSet<(String, ResourceUse)>,
    pub disabled_uses: BTreeSet<ResourceUse>,
    pub lan_discovery: LanDiscovery,
    #[serde(default)]
    pub port_mapping: PortMapping,
    /// Native TCP listener override. The default listens on each available IP family.
    #[serde(default)]
    pub tcp_listen: Option<std::net::SocketAddr>,
    /// Observation origin to optional per-family dial IPs. Omitted families use DNS.
    #[serde(default)]
    pub observation_addresses: BTreeMap<String, iroh::endpoint::ObservationDialAddresses>,
    /// UDP QAD ports by observation origin. Independent of the URL's HTTP port.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub observation_quic_ports: BTreeMap<String, NonZeroU16>,
    #[serde(default)]
    pub udp_direct_disabled: bool,
    /// Direct peer TCP is independent of auxiliary relay permission.
    #[serde(default)]
    pub tcp_direct_disabled: bool,
    /// Forbid ordinary-member data circuits independently of signaling.
    #[serde(default)]
    pub member_data_relay_disabled: bool,
    #[serde(default)]
    pub disabled_tcp_addresses: BTreeSet<std::net::SocketAddr>,
    #[serde(default)]
    pub path_selection: crate::path_selection::PathSelectionPolicy,
    /// Overrides the endpoint's QUIC congestion control at startup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub congestion_control: Option<iroh::endpoint::CongestionControl>,
    #[serde(default)]
    pub maintenance: crate::network_maintenance::MaintenancePolicy,
    #[serde(default)]
    pub business_channel: crate::forwarding::ChannelPolicy,
    /// Explicit trusted native/WSS contact mapping; no implicit public facility.
    #[serde(default)]
    pub mqtt_facilities: Vec<crate::mqtt_datagram::MqttFacility>,
    /// Optional trusted native/WSS mappings supplied by complete invitations.
    /// Empty preserves the existing raw native IRC assembly.
    #[serde(default)]
    pub irc_facilities: Vec<crate::irc_datagram::IrcFacility>,
    /// Explicitly trusted configuration publisher, distinct from membership.
    #[serde(default)]
    pub trusted_update_key: Option<VerifyingKey>,
}

const UPDATE_DOMAIN: &[u8] = b"miopunch/resource-table/1\0";

/// Exact domain-separated table bytes signed with the established Ed25519 API.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SignedResourceTable {
    pub statement: Vec<u8>,
    pub signature: Vec<u8>,
}

impl SignedResourceTable {
    pub fn sign(key: &SigningKey, table: &ResourceTable) -> Result<Self, std::io::Error> {
        let mut statement = UPDATE_DOMAIN.to_vec();
        statement.extend(serde_json::to_vec(table).map_err(std::io::Error::other)?);
        let signature = key.sign(&statement).to_bytes().to_vec();
        Ok(Self {
            statement,
            signature,
        })
    }
}

impl Default for ResourceConfig {
    fn default() -> Self {
        let mut config = Self::with_defaults(ResourceTable {
            revision: 2,
            resources: iroh::defaults::prod::default_relay_map()
                .urls::<Vec<_>>()
                .into_iter()
                .map(|url| Resource {
                    url: url.to_string(),
                    uses: BTreeSet::from([ResourceUse::Observation, ResourceUse::DataRelay]),
                    limitation: "number0 public relay: best effort, no availability guarantee; QAD and end-to-end encrypted relay, not membership authority".into(),
                })
                .chain([
                    Resource {
                        url: "stun://stun.cloudflare.com:3478/".into(),
                        uses: BTreeSet::from([ResourceUse::Observation]),
                        limitation: "Cloudflare documented public STUN/UDP Binding; best effort observation only, no TURN allocation or data relay".into(),
                    },
                    Resource {
                        url: "stun://global.stun.twilio.com:3478/".into(),
                        uses: BTreeSet::from([ResourceUse::Observation]),
                        limitation: "Twilio documented public STUN/UDP Binding; best effort observation only, no TURN allocation or data relay".into(),
                    },
                    Resource {
                        url: "stun+tcp://turn.cloudflare.com:3478/".into(),
                        uses: BTreeSet::from([ResourceUse::Observation]),
                        limitation: "Cloudflare actual TCP Binding verified in MIOPUNCH-64; observation only when TCP explicitly enabled, not TURN or a data relay".into(),
                    },
                ])
                .collect(),
        });
        config.lan_discovery = LanDiscovery::Active;
        config.port_mapping = PortMapping::NatPmp;
        config
    }
}

impl ResourceConfig {
    pub(crate) fn validate_contact_facilities(&self) -> std::io::Result<()> {
        self.validate_mqtt_facilities()?;
        if self.irc_facilities.len() > 4 {
            return Err(std::io::Error::other("too many IRC facilities"));
        }
        let mut ids: BTreeSet<_> = self.mqtt_facilities.iter().map(|f| &f.logical_id).collect();
        for facility in &self.irc_facilities {
            facility.validate()?;
            if !ids.insert(&facility.logical_id) {
                return Err(std::io::Error::other("duplicate signaling facility"));
            }
        }
        Ok(())
    }
    pub(crate) fn allowed_irc_facilities(&self) -> Vec<&crate::irc_datagram::IrcFacility> {
        let disabled: Vec<_> = self
            .disabled
            .iter()
            .filter(|(_, usage)| *usage == ResourceUse::Signaling)
            .map(|(url, _)| url.clone())
            .collect();
        self.irc_facilities
            .iter()
            .filter(|facility| {
                self.allows(&facility.native_url, ResourceUse::Signaling)
                    && facility.check_allowed(&disabled).is_ok()
            })
            .collect()
    }
    /// Permitted RFC 8489 UDP observers, separate from HTTPS QAD facilities.
    pub fn udp_stun_resources(&self) -> Vec<iroh::RelayUrl> {
        self.stun_resources("stun")
    }

    /// Permitted STUN-over-TCP service names, resolved at the actual endpoint.
    pub fn tcp_stun_resources(&self) -> Vec<iroh::RelayUrl> {
        self.stun_resources("stun+tcp")
    }

    fn stun_resources(&self, scheme: &str) -> Vec<iroh::RelayUrl> {
        let mut origins = BTreeMap::new();
        for resource in self
            .replacement
            .as_ref()
            .unwrap_or(&self.defaults.resources)
        {
            let Ok(url) = resource.url.parse::<iroh::RelayUrl>() else {
                continue;
            };
            if url.scheme() == scheme && self.allows(&resource.url, ResourceUse::Observation) {
                origins.insert(resource_origin(&resource.url).unwrap(), url);
            }
        }
        origins.into_values().collect()
    }
    pub(crate) fn validate_mqtt_facilities(&self) -> std::io::Result<()> {
        if self.mqtt_facilities.len() > 4 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "too many explicit MQTT facilities",
            ));
        }
        let mut ids = std::collections::BTreeSet::new();
        for facility in &self.mqtt_facilities {
            crate::mqtt_datagram::MqttFacility::new(
                facility.logical_id.clone(),
                facility.native_url.clone(),
                facility.wss_url.clone(),
            )?;
            if !ids.insert(&facility.logical_id) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "duplicate MQTT facility",
                ));
            }
        }
        Ok(())
    }
    pub(crate) fn allowed_mqtt_facilities(&self) -> Vec<&crate::mqtt_datagram::MqttFacility> {
        let disabled: Vec<_> = self
            .disabled
            .iter()
            .filter(|(_, purpose)| *purpose == ResourceUse::Signaling)
            .map(|(url, _)| url.clone())
            .collect();
        self.mqtt_facilities
            .iter()
            .filter(|facility| {
                self.allows(&facility.native_url, ResourceUse::Signaling)
                    && facility.check_allowed(&disabled).is_ok()
            })
            .collect()
    }
    /// A configured mapping reserves its physical native origin even when the
    /// mapping is disabled. A spelling/default-port alias cannot borrow raw
    /// signaling permission and bypass the mapping's WSS/logical-ID consent.
    pub(crate) fn has_mqtt_mapping_for(&self, resource: &RelayUrl) -> bool {
        self.mqtt_facilities
            .iter()
            .any(|facility| same_contact_origin(&facility.native_url, resource.as_str()))
    }
    pub(crate) fn has_irc_mapping_for(&self, resource: &RelayUrl) -> bool {
        self.irc_facilities
            .iter()
            .any(|facility| same_contact_origin(&facility.native_url, resource.as_str()))
    }
    /// Raw carriers cannot borrow a configured mapping's native permission.
    /// Share this selection with discovery before it makes any broker contact;
    /// mapped logical tags are not compatible with legacy raw discovery tags.
    pub(crate) fn raw_mqtt_resources(&self) -> Vec<iroh::RelayUrl> {
        self.signaling_resources("mqtt")
            .into_iter()
            .filter(|url| !self.has_mqtt_mapping_for(url))
            .collect()
    }
    pub(crate) fn raw_irc_resources(&self) -> Vec<iroh::RelayUrl> {
        self.signaling_resources("irc")
            .into_iter()
            .filter(|url| !self.has_irc_mapping_for(url))
            .collect()
    }
    fn signaling_resources(&self, scheme: &str) -> Vec<iroh::RelayUrl> {
        let mut origins = BTreeMap::new();
        for resource in self
            .replacement
            .as_ref()
            .unwrap_or(&self.defaults.resources)
        {
            let Ok(url) = resource.url.parse::<iroh::RelayUrl>() else {
                continue;
            };
            if url.scheme() == scheme && self.allows(&resource.url, ResourceUse::Signaling) {
                origins.insert(resource_origin(&resource.url).unwrap(), url);
            }
        }
        origins.into_values().collect()
    }
    pub fn with_defaults(defaults: ResourceTable) -> Self {
        Self {
            defaults,
            replacement: None,
            disabled: BTreeSet::new(),
            disabled_uses: BTreeSet::new(),
            lan_discovery: LanDiscovery::Disabled,
            port_mapping: PortMapping::Disabled,
            tcp_listen: None,
            observation_addresses: BTreeMap::new(),
            observation_quic_ports: BTreeMap::new(),
            udp_direct_disabled: false,
            tcp_direct_disabled: false,
            member_data_relay_disabled: false,
            disabled_tcp_addresses: BTreeSet::new(),
            path_selection: Default::default(),
            congestion_control: None,
            maintenance: Default::default(),
            business_channel: Default::default(),
            mqtt_facilities: Vec::new(),
            irc_facilities: Vec::new(),
            trusted_update_key: None,
        }
    }

    pub fn allows(&self, url: &str, usage: ResourceUse) -> bool {
        let Some(origin) = resource_origin(url) else {
            return false;
        };
        !self.disabled_uses.contains(&usage)
            && !self
                .disabled
                .iter()
                .any(|(disabled, purpose)| *purpose == usage && same_contact_origin(disabled, url))
            && self
                .replacement
                .as_ref()
                .unwrap_or(&self.defaults.resources)
                .iter()
                .any(|resource| {
                    resource_origin(&resource.url).as_ref() == Some(&origin)
                        && resource.uses.contains(&usage)
                })
    }

    /// Freeze the same startup consent as `allows`, without reparsing the
    /// configured origins while QUIC holds its connection lock on every send.
    pub(crate) fn prepare_resource_permission(
        &self,
    ) -> impl Fn(&RelayUrl, ResourceUse) -> bool + Send + Sync + use<> {
        let allowed: Vec<(RelayUrl, BTreeSet<ResourceUse>)> = self
            .replacement
            .as_ref()
            .unwrap_or(&self.defaults.resources)
            .iter()
            .filter_map(|resource| {
                let url = resource.url.parse().ok()?;
                let uses = resource
                    .uses
                    .iter()
                    .copied()
                    .filter(|usage| self.allows(&resource.url, *usage))
                    .collect::<BTreeSet<_>>();
                (!uses.is_empty()).then_some((url, uses))
            })
            .collect();
        move |url, usage| {
            if !url.username().is_empty() || url.password().is_some() {
                return false;
            }
            let Some(host) = url.host_str().map(|host| host.trim_end_matches('.')) else {
                return false;
            };
            if host.is_empty() {
                return false;
            }
            allowed.iter().any(|(origin, uses)| {
                uses.contains(&usage)
                    && origin.scheme() == url.scheme()
                    && origin.port() == url.port()
                    && origin.host_str().is_some_and(|allowed_host| {
                        allowed_host
                            .trim_end_matches('.')
                            .eq_ignore_ascii_case(host)
                    })
            })
        }
    }

    pub(crate) fn observation_dial_addresses(
        &self,
        url: &RelayUrl,
    ) -> iroh::endpoint::ObservationDialAddresses {
        resource_origin(url.as_str())
            .and_then(|origin| self.observation_addresses.get(&origin))
            .cloned()
            .unwrap_or_default()
    }

    pub fn relay_map(&self, usage: ResourceUse) -> Result<RelayMap, std::io::Error> {
        self.replacement
            .as_ref()
            .unwrap_or(&self.defaults.resources)
            .iter()
            .filter(|resource| self.allows(&resource.url, usage))
            .filter(|resource| {
                resource
                    .url
                    .parse::<RelayUrl>()
                    .is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
            })
            .map(|resource| {
                resource
                    .url
                    .parse::<RelayUrl>()
                    .map(|url| {
                        let mut relay = RelayConfig::from(url);
                        if usage == ResourceUse::Observation {
                            if let Some(quic) = &mut relay.quic {
                                quic.dial_addresses = self.observation_dial_addresses(&relay.url);
                                if let Some(port) = resource_origin(relay.url.as_str())
                                    .and_then(|origin| self.observation_quic_ports.get(&origin))
                                {
                                    quic.port = port.get();
                                }
                            }
                        }
                        relay
                    })
                    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(RelayMap::from_iter)
    }

    /// A trusted client-release table update; never consumes an untrusted lookup
    /// response. Local replacement and disables remain separate from the table.
    fn update_release_table(&mut self, table: ResourceTable) -> Result<(), std::io::Error> {
        if table.revision <= self.defaults.revision {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "resource table rollback",
            ));
        }
        self.defaults = table;
        Ok(())
    }

    pub fn apply_signed_update(
        &mut self,
        update: &SignedResourceTable,
    ) -> Result<(), std::io::Error> {
        let denied = || {
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "untrusted resource update",
            )
        };
        let key = self.trusted_update_key.ok_or_else(denied)?;
        if update.statement.len() > 64 * 1024 {
            return Err(denied());
        }
        let signature = Signature::from_bytes(
            &update
                .signature
                .as_slice()
                .try_into()
                .map_err(|_| denied())?,
        );
        if !key.verify(&update.statement, &signature) {
            return Err(denied());
        }
        let payload = update
            .statement
            .strip_prefix(UPDATE_DOMAIN)
            .ok_or_else(denied)?;
        let table = serde_json::from_slice(payload).map_err(std::io::Error::other)?;
        self.update_release_table(table)
    }

    pub fn load(path: &Path) -> Result<Self, std::io::Error> {
        match std::fs::read(path) {
            Ok(bytes) => {
                let mut stored: serde_json::Value =
                    serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
                // Migrate persisted node settings only. New configuration inputs
                // still reject the retired business byte limits.
                if let Some(policy) = stored
                    .get_mut("business_channel")
                    .and_then(|v| v.as_object_mut())
                {
                    policy.remove("channel_bytes");
                    policy.remove("node_bytes_per_direction");
                }
                serde_json::from_value(stored).map_err(std::io::Error::other)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err),
        }
    }

    /// A personally trusted import replaces resources, not local restrictions,
    /// publisher trust, or LAN disclosure choices. Effective on the next start.
    pub fn import_trusted_replacement(
        &mut self,
        resources: Vec<Resource>,
    ) -> Result<(), std::io::Error> {
        if resources
            .iter()
            .any(|resource| resource_origin(&resource.url).is_none())
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid resource origin",
            ));
        }
        self.replacement = Some(resources);
        Ok(())
    }

    pub fn configure(
        &self,
        builder: iroh::endpoint::Builder,
    ) -> Result<iroh::endpoint::Builder, std::io::Error> {
        self.configure_with_tcp(builder).map(|(builder, _)| builder)
    }

    pub(crate) fn configure_with_tcp(
        &self,
        builder: iroh::endpoint::Builder,
    ) -> Result<
        (
            iroh::endpoint::Builder,
            Option<crate::tcp_transport::TcpTransport>,
        ),
        std::io::Error,
    > {
        self.configure_with_tcp_and_rtc(builder, false, None)
    }

    pub(crate) fn configure_with_tcp_and_rtc(
        &self,
        builder: iroh::endpoint::Builder,
        rtc_installed: bool,
        member_relay: Option<crate::shared_member_relay::MemberRelay>,
    ) -> Result<
        (
            iroh::endpoint::Builder,
            Option<crate::tcp_transport::TcpTransport>,
        ),
        std::io::Error,
    > {
        let permits_resource = self.prepare_resource_permission();
        let builder = builder.default_connection_path_selector(
            self.path_selection
                .selector_with_native_rtc(rtc_installed)?,
        );
        let builder = match self.congestion_control {
            Some(control) => builder.congestion_control(control),
            None => builder,
        };
        let builder = if self.udp_direct_disabled {
            builder.clear_ip_transports()
        } else {
            builder
        };
        let tcp = (!self.tcp_direct_disabled).then(|| {
            let traffic = std::sync::Arc::new(crate::tcp_transport::Traffic::default());
            let mut transport = match self.tcp_listen {
                Some(address) => crate::tcp_transport::TcpTransport::listen(address, traffic),
                None => crate::tcp_transport::TcpTransport::dual_stack(traffic),
            };
            if self.port_mapping == PortMapping::NatPmp {
                transport = transport.with_nat_pmp_mapping();
            }
            if !self.tcp_stun_resources().is_empty() {
                transport = transport.with_punching();
            }
            transport
        });
        let builder = if let Some(transport) = &tcp {
            builder.add_custom_transport(std::sync::Arc::new(transport.clone()))
        } else {
            builder
        };
        let builder = builder.portmapper_config(match self.port_mapping {
            PortMapping::Disabled => iroh::endpoint::PortmapperConfig::Disabled,
            PortMapping::NatPmp => iroh::endpoint::PortmapperConfig::NatPmp,
        });
        let observation_config = self.clone();
        let custom_config = self.clone();
        Ok((
            builder.relay_resource_policy(
                iroh::endpoint::RelayResourcePolicy::new(move |url, usage| {
                    permits_resource(
                        url,
                        match usage {
                            iroh::endpoint::RelayResourceUse::DataRelay => ResourceUse::DataRelay,
                            iroh::endpoint::RelayResourceUse::Observation => {
                                ResourceUse::Observation
                            }
                            iroh::endpoint::RelayResourceUse::Signaling => ResourceUse::Signaling,
                            iroh::endpoint::RelayResourceUse::Lookup => ResourceUse::Lookup,
                        },
                    )
                })
                .with_custom_addresses(move |addr| {
                    if addr.id() == crate::member_transport::DATA_TRANSPORT_ID
                        && let Some(relay) = &member_relay
                    {
                        return relay.permits_address(addr);
                    }
                    custom_config.allows_custom(addr)
                })
                .with_observation_addresses(move |url| {
                    observation_config.observation_dial_addresses(url)
                }),
            ),
            tcp,
        ))
    }

    /// Recognized TCP candidates are checked at actual fork send; unknown
    /// custom carriers retain their own auxiliary/use qualification.
    pub fn allows_custom(&self, address: &iroh_base::CustomAddr) -> bool {
        if address.id() == crate::member_transport::DATA_TRANSPORT_ID {
            return self.allows_member_data_relay();
        }
        if address.id() != crate::tcp_transport::DATA_TRANSPORT_ID {
            return true;
        }
        !self.tcp_direct_disabled
            && crate::tcp_transport::TcpTransport::socket_addr(address)
                .is_ok_and(|addr| !self.disabled_tcp_addresses.contains(&addr))
    }

    pub(crate) fn allows_member_data_relay(&self) -> bool {
        !self.member_data_relay_disabled && !self.disabled_uses.contains(&ResourceUse::DataRelay)
    }

    pub(crate) fn allows_member_contact_carrier(&self, address: &iroh_base::CustomAddr) -> bool {
        !self.disabled_uses.contains(&ResourceUse::Signaling)
            && Self::is_restricted_contact_carrier(address.id())
    }

    pub(crate) fn is_restricted_contact_carrier(id: u64) -> bool {
        matches!(
            id,
            crate::member_transport::TRANSPORT_ID
                | crate::mqtt_datagram::TRANSPORT_ID
                | crate::irc_datagram::TRANSPORT_ID
        )
    }
}

/// Resource identity is the service origin, not an input URL's spelling or
/// fixed protocol path. A DNS absolute-name suffix also names the same service.
pub(crate) fn resource_origin(value: &str) -> Option<String> {
    let parsed: RelayUrl = value.parse().ok()?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let mut normalized = std::ops::Deref::deref(&parsed).clone();
    let host = normalized
        .host_str()?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    normalized.set_host(Some(&host)).ok()?;
    normalized.set_path("/");
    normalized.set_query(None);
    normalized.set_fragment(None);
    Some(normalized.to_string())
}

fn same_contact_origin(left: &str, right: &str) -> bool {
    fn origin(value: &str) -> Option<String> {
        let normalized = resource_origin(value)?;
        let parsed: RelayUrl = normalized.parse().ok()?;
        let mut url = std::ops::Deref::deref(&parsed).clone();
        if url.port().is_none() {
            let port = match url.scheme() {
                "mqtt" => 1883,
                "mqtts" => 8883,
                "irc" => 6667,
                "ircs" => 6697,
                "stun" | "stun+tcp" => 3478,
                _ => return Some(normalized),
            };
            url.set_port(Some(port)).ok()?;
        }
        Some(url.to_string())
    }
    // resource_origin also defines legacy raw-MQTT wire tags. Keep those
    // bytes unchanged; this stricter comparison only prevents raw fallback.
    origin(left).is_some_and(|left| origin(right).as_ref() == Some(&left))
}

#[derive(Default)]
struct ContactBackoff {
    failures: u32,
    retry_at: Option<Instant>,
    cause: Option<String>,
    in_flight: bool,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum ContactClass {
    Foreground,
    Background,
    Rotation,
    Standby,
}

type ContactStates =
    std::sync::Arc<std::sync::Mutex<BTreeMap<(iroh::EndpointId, ContactClass), ContactBackoff>>>;

pub(crate) struct ContactAttempt {
    states: ContactStates,
    id: iroh::EndpointId,
    class: ContactClass,
}
impl ContactAttempt {
    fn begin(
        states: &ContactStates,
        id: iroh::EndpointId,
        class: ContactClass,
        deadline: n0_future::time::Instant,
    ) -> Result<Self, ResourceContactError> {
        let timeout = deadline.saturating_duration_since(n0_future::time::Instant::now());
        if timeout.is_zero() {
            return Err(ResourceContactError::TemporarilyUnreachable {
                retry_after: timeout,
                cause: Some("contact caller deadline expired".into()),
            });
        }
        let mut backoff = states.lock().expect("contact budget");
        let state = backoff.entry((id, class)).or_default();
        if state.in_flight {
            return Err(ResourceContactError::TemporarilyUnreachable {
                retry_after: timeout,
                cause: Some("contact attempt already in flight for this identity".into()),
            });
        }
        if let Some(retry_after) = state
            .retry_at
            .and_then(|at| at.checked_duration_since(Instant::now()))
        {
            return Err(ResourceContactError::TemporarilyUnreachable {
                retry_after,
                cause: state.cause.clone(),
            });
        }
        state.in_flight = true;
        Ok(Self {
            states: states.clone(),
            id,
            class,
        })
    }

    pub(crate) fn succeeded(&self) {
        let mut states = self.states.lock().expect("contact budget");
        for class in [
            ContactClass::Foreground,
            ContactClass::Background,
            ContactClass::Rotation,
            ContactClass::Standby,
        ] {
            if let Some(state) = states.get_mut(&(self.id, class)) {
                state.reset();
            }
        }
    }

    pub(crate) fn failed(&self, cause: String) -> ResourceContactError {
        self.states
            .lock()
            .expect("contact budget")
            .entry((self.id, self.class))
            .or_default()
            .failed(cause)
    }
}
impl Drop for ContactAttempt {
    fn drop(&mut self) {
        if let Some(state) = self
            .states
            .lock()
            .expect("contact budget")
            .get_mut(&(self.id, self.class))
        {
            state.in_flight = false;
        }
    }
}

impl ContactBackoff {
    fn reset(&mut self) {
        self.failures = 0;
        self.retry_at = None;
        self.cause = None;
    }

    fn failed(&mut self, cause: String) -> ResourceContactError {
        let seconds = 1u64 << self.failures.min(5);
        self.failures = self.failures.saturating_add(1);
        let retry_after = Duration::from_secs(seconds);
        self.retry_at = Some(Instant::now() + retry_after);
        self.cause = Some(cause);
        ResourceContactError::TemporarilyUnreachable {
            retry_after,
            cause: self.cause.clone(),
        }
    }
}

#[derive(Debug, Error)]
pub enum ResourceContactError {
    #[error("temporarily unreachable; retry after {retry_after:?}")]
    TemporarilyUnreachable {
        retry_after: Duration,
        cause: Option<String>,
    },
    #[error("resource configuration failed: {0}")]
    Configuration(#[from] std::io::Error),
    #[error(transparent)]
    PathBudget(crate::connection_coordinator::ConnectError),
}

const MAX_PENDING_CONTACT_OBSERVATIONS: usize = 64;

struct ContactObservationQueue<T> {
    state: std::sync::Mutex<ContactObservationState<T>>,
}

struct ContactObservationState<T> {
    order: std::collections::VecDeque<iroh::EndpointId>,
    latest: std::collections::HashMap<iroh::EndpointId, T>,
    worker_running: bool,
}

impl<T> Default for ContactObservationQueue<T> {
    fn default() -> Self {
        Self {
            state: std::sync::Mutex::new(ContactObservationState {
                order: std::collections::VecDeque::new(),
                latest: std::collections::HashMap::new(),
                worker_running: false,
            }),
        }
    }
}

impl<T: Send + 'static> ContactObservationQueue<T> {
    fn enqueue_with<F, Fut>(
        self: &std::sync::Arc<Self>,
        peer: iroh::EndpointId,
        item: T,
        run: F,
    ) where
        F: Fn(T) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let start_worker = {
            let mut state = self.state.lock().unwrap();
            if state.latest.contains_key(&peer) {
                state.latest.insert(peer, item);
            } else {
                while state.latest.len() >= MAX_PENDING_CONTACT_OBSERVATIONS {
                    let Some(oldest) = state.order.pop_front() else {
                        break;
                    };
                    state.latest.remove(&oldest);
                }
                state.order.push_back(peer);
                state.latest.insert(peer, item);
            }
            if state.worker_running {
                false
            } else {
                state.worker_running = true;
                true
            }
        };
        if start_worker {
            let queue = self.clone();
            tokio::spawn(async move {
                loop {
                    let next = {
                        let mut state = queue.state.lock().unwrap();
                        let mut picked = None;
                        while let Some(peer) = state.order.pop_front() {
                            if let Some(item) = state.latest.remove(&peer) {
                                picked = Some(item);
                                break;
                            }
                        }
                        if picked.is_none() {
                            state.worker_running = false;
                        }
                        picked
                    };
                    let Some(item) = next else { break };
                    run(item).await;
                }
            });
        }
    }
}

// Service ACL updates go to the owners of the affected streams, including
// forwarding. Revoking a service grant must leave unrelated streams on this
// shared member carrier alone.
type MemberSessionInstaller =
    std::sync::Arc<dyn Fn(&iroh::endpoint::MemberConnection) + Send + Sync>;

/// One configured endpoint and its contact budget. Candidate selection and
/// path maintenance remain in the original iroh engine, not a parallel loop.
pub struct ResourceEndpoint {
    endpoint: iroh::endpoint::RestrictedEndpoint,
    config: ResourceConfig,
    timeout: Duration,
    backoff: ContactStates,
    pub(crate) contacts: iroh::address_lookup::memory::MemoryLookup,
    pub(crate) member_contacts: Option<std::sync::Arc<crate::member_contacts::MemberContacts>>,
    contact_observations: std::sync::Arc<ContactObservationQueue<iroh::endpoint::MemberConnection>>,
    member_session_installer: std::sync::Mutex<Option<MemberSessionInstaller>>,
    pub(crate) member_fusion: Option<(
        iroh::endpoint::MemberFusionEndpoint,
        crate::admission_gate::AdmissionGate,
    )>,
    pub(crate) member_relay: Option<crate::member_relay_provider::MemberRelayProvider>,
    responders: std::sync::Mutex<Vec<(String, crate::mqtt_discovery::LiveResponder)>>,
    tcp: Option<crate::tcp_transport::TcpTransport>,
    native: Option<crate::native_path_adapter::NativePathAdapter>,
    mqtt: Vec<std::sync::Arc<crate::mqtt_transport::MqttTransport>>,
    contact_listeners: Vec<crate::contact_listener::ContactListenerControl>,
    #[cfg(feature = "rtc-probe")]
    rtc: Option<crate::rtc_transport::RtcTransport>,
}

/// One observation of a retained connection opened from the real TCP carrier's
/// listening port. Its mapping is TCP-specific; it is never a UDP candidate or
/// proof that another destination has the same mapping or is reachable.
pub struct TcpStunObservation {
    pub observer: iroh::RelayUrl,
    pub destination: std::net::SocketAddr,
    pub listener: std::net::SocketAddr,
    pub local_addr: std::net::SocketAddr,
    pub mapped: std::net::SocketAddr,
    pub observed_at: Instant,
    pub valid_until: Instant,
    stream: std::sync::Weak<tokio::net::TcpStream>,
    endpoint: iroh::endpoint::RestrictedEndpoint,
    generation: iroh::endpoint::ObservationValidity,
    request: tokio_util::sync::CancellationToken,
}

impl TcpStunObservation {
    pub fn is_fresh(&self) -> bool {
        if self.endpoint.is_closed()
            || !self.generation.is_current()
            || self.request.is_cancelled()
            || Instant::now() >= self.valid_until
        {
            return false;
        }
        self.stream.upgrade().is_some_and(|stream| {
            matches!(stream.try_read(&mut [0; 1]), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        })
    }
}

/// Choose bounded bootstrap hints while retaining contact and both direct families.
/// Full ordinary candidate exchange belongs to the admitted member connection.
pub(crate) fn bounded_contact_hint(
    mut address: iroh::EndpointAddr,
    limit: usize,
) -> iroh::EndpointAddr {
    if address.addrs.len() > limit {
        // Contact material contains bounded bootstrap hints. Reserve opportunities
        // for contact/relay and each direct family; the member session later
        // carries the complete TCP candidate set.
        let mut groups: [Vec<_>; 6] = std::array::from_fn(|_| Vec::new());
        for route in std::mem::take(&mut address.addrs) {
            let group = match &route {
                iroh::TransportAddr::Relay(_) => 0,
                iroh::TransportAddr::Custom(custom) => {
                    match crate::tcp_transport::TcpTransport::socket_addr(custom) {
                        Ok(addr) if addr.is_ipv4() => 2,
                        Ok(_) => 3,
                        Err(_) => 1,
                    }
                }
                iroh::TransportAddr::Ip(addr) if addr.is_ipv4() => 4,
                _ => 5,
            };
            groups[group].push(route);
        }
        let mut groups = groups.map(Vec::into_iter);
        while address.addrs.len() < limit {
            let mut added = false;
            for group in &mut groups {
                if let Some(route) = group.next() {
                    address.addrs.insert(route);
                    added = true;
                    if address.addrs.len() == limit {
                        break;
                    }
                }
            }
            if !added {
                break;
            }
        }
    }
    address
}

impl ResourceEndpoint {
    pub(crate) fn invitation_contact(
        &self,
    ) -> std::io::Result<(
        iroh::EndpointAddr,
        crate::client_invitation::BootstrapContact,
    )> {
        use iroh::endpoint::transports::CustomTransport;
        let mut bootstrap = crate::client_invitation::BootstrapContact {
            relays: self
                .config
                .relay_map(ResourceUse::DataRelay)?
                .urls::<Vec<_>>()
                .into_iter()
                .map(|url| url.to_string())
                .collect(),
            irc: self
                .config
                .allowed_irc_facilities()
                .into_iter()
                .cloned()
                .collect(),
            ..Default::default()
        };
        for transport in &self.mqtt {
            if let Some(facility) = transport.facility() {
                bootstrap.mqtt.push(facility.clone());
            } else if let Some((url, _)) = transport.resource() {
                bootstrap.native_signaling.push(url.to_string());
            }
        }
        bootstrap.native_signaling.extend(
            self.config
                .raw_irc_resources()
                .into_iter()
                .map(|url| url.to_string()),
        );
        let mut address = self.endpoint.addr();
        address.addrs.retain(|route| match route {
            iroh::TransportAddr::Ip(_) => !self.config.udp_direct_disabled,
            iroh::TransportAddr::Relay(url) => {
                self.config.allows(url.as_str(), ResourceUse::DataRelay)
            }
            _ => false,
        });
        address.addrs.extend(
            self.endpoint
                .custom_addrs()
                .into_iter()
                .filter(|addr| {
                    matches!(
                        addr.id(),
                        crate::mqtt_datagram::TRANSPORT_ID
                            | crate::irc_datagram::TRANSPORT_ID
                            | crate::tcp_transport::DATA_TRANSPORT_ID
                    ) && self.config.allows_custom(addr)
                })
                .map(iroh::TransportAddr::Custom),
        );
        let address =
            bounded_contact_hint(address, crate::client_invitation::MAX_CONTACT_ADDRESSES);
        bootstrap.validate()?;
        Ok((address, bootstrap))
    }
    pub(crate) fn new(
        endpoint: iroh::endpoint::RestrictedEndpoint,
        config: ResourceConfig,
    ) -> Self {
        let endpoint = endpoint
            .with_admission_timeout(crate::connection_budget::DEFAULT)
            .expect("the SDK default contact budget is positive");
        Self {
            endpoint,
            config,
            timeout: crate::connection_budget::DEFAULT,
            backoff: Default::default(),
            contacts: iroh::address_lookup::memory::MemoryLookup::new(),
            member_contacts: None,
            contact_observations: std::sync::Arc::new(ContactObservationQueue::default()),
            member_session_installer: std::sync::Mutex::new(None),
            member_fusion: None,
            member_relay: None,
            responders: Default::default(),
            tcp: None,
            native: None,
            mqtt: Vec::new(),
            contact_listeners: Vec::new(),
            #[cfg(feature = "rtc-probe")]
            rtc: None,
        }
    }

    pub fn endpoint(&self) -> &iroh::endpoint::RestrictedEndpoint {
        &self.endpoint
    }
    /// Retain address announcements received through this member's authenticated
    /// connection. Hints remain subject to admission and resource permission on
    /// every dial; an announcement alone does not prove direct reachability.
    pub fn remember_member_contact(
        &self,
        connection: &iroh::endpoint::Connection,
        address: iroh::EndpointAddr,
    ) -> std::io::Result<()> {
        self.member_contacts
            .as_ref()
            .ok_or_else(|| std::io::Error::other("member contact store absent"))?
            .advertised(connection, address)
    }
    /// Common SDK entry with purpose and caller budget, without carrier flags.
    pub fn coordinator(&self) -> crate::connection_coordinator::ConnectionCoordinator {
        use crate::connection_coordinator::{RELAY, TCP, UDP};
        let permitted = if !self.config.udp_direct_disabled {
            UDP
        } else {
            0
        } | if !self.config.tcp_direct_disabled && self.tcp.is_some() {
            TCP
        } else {
            0
        } | if self
            .config
            .relay_map(ResourceUse::DataRelay)
            .is_ok_and(|relays| !relays.is_empty())
        {
            RELAY
        } else {
            0
        };
        #[cfg(feature = "rtc-probe")]
        let permitted = permitted
            | if self.rtc.as_ref().is_some_and(|rtc| rtc.resource_allowed()) {
                crate::connection_coordinator::RTC
            } else {
                0
            };
        let mut permitted = permitted;
        let mut contact_ids = Vec::new();
        // Direct TCP can carry the same restricted TLS bootstrap as IP/relay.
        // Register only the installed, permitted carrier; the admission gate
        // and common coordinator still decide when any data may be released.
        if permitted & TCP != 0 {
            contact_ids.push(crate::tcp_transport::DATA_TRANSPORT_ID);
        }
        if !self.config.member_data_relay_disabled
            && !self.config.disabled_uses.contains(&ResourceUse::DataRelay)
            && self
                .endpoint
                .custom_addrs()
                .iter()
                .any(|address| address.id() == crate::member_transport::DATA_TRANSPORT_ID)
        {
            permitted |= RELAY;
            contact_ids.push(crate::member_transport::DATA_TRANSPORT_ID);
        }
        contact_ids.extend(self.signaling_contact_ids());
        crate::connection_coordinator::ConnectionCoordinator::new_restricted(
            self.endpoint.clone(),
            permitted,
            contact_ids,
        )
        .with_member_contact(crate::member_transport::TRANSPORT_ID)
        .with_member_data(crate::member_transport::DATA_TRANSPORT_ID)
        .with_member_contacts(self.member_contacts.clone().map(|contacts| {
            contacts as std::sync::Arc<dyn crate::connection_coordinator::MemberContactBook>
        }))
    }

    fn signaling_contact_ids(&self) -> Vec<u64> {
        let mut ids = Vec::new();
        if !self.config.disabled_uses.contains(&ResourceUse::Signaling) {
            if self.contact_listeners.iter().any(|listener| {
                listener.status().phase != crate::contact_listener::ContactListenerPhase::Stopped
            }) {
                ids.push(crate::mqtt_datagram::TRANSPORT_ID);
            }
            if self
                .endpoint
                .custom_addrs()
                .iter()
                .any(|address| address.id() == crate::member_transport::TRANSPORT_ID)
            {
                ids.push(crate::member_transport::TRANSPORT_ID);
            }
            if self
                .endpoint
                .custom_addrs()
                .iter()
                .any(|address| address.id() == crate::irc_datagram::TRANSPORT_ID)
            {
                ids.push(crate::irc_datagram::TRANSPORT_ID);
            }
        }
        ids
    }
    #[cfg(feature = "rtc-probe")]
    pub(crate) fn with_rtc(mut self, rtc: Option<crate::rtc_transport::RtcTransport>) -> Self {
        self.rtc = rtc;
        self
    }
    #[cfg(feature = "rtc-probe")]
    pub(crate) fn install_rtc_withdrawal_handler(
        self: &std::sync::Arc<Self>,
        gate: crate::admission_gate::AdmissionGate,
    ) {
        if let Some(rtc) = &self.rtc {
            let resources = std::sync::Arc::downgrade(self);
            rtc.on_resource_withdrawal(move |originals| {
                if let Some(resources) = resources.upgrade() {
                    resources
                        .active_coordinator(gate.clone())
                        .settle_rtc_resource_withdrawal(&resources, originals);
                }
            });
        }
    }
    pub(crate) fn retire_replaced_rtc(&self, original: &iroh::endpoint::Connection) {
        #[cfg(feature = "rtc-probe")]
        if self
            .rtc
            .as_ref()
            .is_some_and(|rtc| rtc.retire_connection(original))
        {
            for path in original.paths().iter().filter(|path| matches!(path.remote_addr(),
                iroh::TransportAddr::Custom(addr) if addr.id() == crate::rtc_transport::TRANSPORT_ID)) {
                let _ = path.close();
            }
        }
        #[cfg(not(feature = "rtc-probe"))]
        let _ = original;
    }

    pub(crate) fn with_tcp(mut self, tcp: Option<crate::tcp_transport::TcpTransport>) -> Self {
        self.tcp = tcp;
        self
    }

    pub(crate) fn tcp_transport(&self) -> Option<&crate::tcp_transport::TcpTransport> {
        self.tcp.as_ref()
    }

    #[cfg(all(test, feature = "nat-lab-test-hooks"))]
    pub(crate) fn test_tcp_channel_source(
        &self,
        peer: std::net::SocketAddr,
    ) -> Option<std::net::SocketAddr> {
        self.tcp.as_ref()?.test_channel_source(peer)
    }

    pub(crate) fn with_native(
        mut self,
        native: Option<crate::native_path_adapter::NativePathAdapter>,
    ) -> Self {
        self.native = native;
        self
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn active_coordinator(
        &self,
        gate: crate::admission_gate::AdmissionGate,
    ) -> crate::connection_coordinator::CoordinatorHook {
        let relay_allowed = self
            .config
            .relay_map(ResourceUse::DataRelay)
            .is_ok_and(|relays| !relays.is_empty());
        let coordinator = crate::connection_coordinator::CoordinatorHook::new(
            gate,
            self.native
                .as_ref()
                .is_some_and(|native| native.udp_available()),
        )
        .with_resources(self.config.clone())
        .with_relay(relay_allowed);
        let coordinator = if let Some(native) = &self.native {
            coordinator.with_native(native.clone())
        } else {
            coordinator
        };
        #[cfg(feature = "rtc-probe")]
        let coordinator = coordinator.with_rtc(self.rtc.clone());
        coordinator
    }

    pub(crate) fn with_mqtt(
        mut self,
        mqtt: Vec<std::sync::Arc<crate::mqtt_transport::MqttTransport>>,
    ) -> Self {
        self.mqtt = mqtt;
        self
    }

    pub(crate) fn with_contact_listeners(
        mut self,
        listeners: Vec<crate::contact_listener::ContactListenerControl>,
    ) -> Self {
        self.contact_listeners = listeners;
        self
    }

    pub(crate) fn contact_listener(
        &self,
    ) -> Option<&crate::contact_listener::ContactListenerControl> {
        self.contact_listeners
            .iter()
            .find(|listener| {
                listener.status().phase == crate::contact_listener::ContactListenerPhase::Ready
            })
            .or_else(|| self.contact_listeners.first())
    }

    /// The actual selected carrier is authoritative; callers cannot disable an
    /// unknown facility or substitute a native alias for a full saved WSS mapping.
    pub(crate) fn disabled_contact_configuration(
        &self,
        mut config: ResourceConfig,
    ) -> std::io::Result<ResourceConfig> {
        use iroh::endpoint::transports::CustomTransport;
        let listener = self.contact_listener().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no owned MQTT signaling listener",
            )
        })?;
        let url = listener.resource_url();
        let transport = self
            .mqtt
            .iter()
            .find(|transport| {
                transport
                    .resource()
                    .is_some_and(|(resource, _)| resource == url)
            })
            .ok_or_else(|| std::io::Error::other("owned contact carrier absent"))?;
        config.validate_mqtt_facilities()?;
        if let Some(facility) = transport.facility() {
            if !config
                .mqtt_facilities
                .iter()
                .any(|saved| saved.validate().is_ok_and(|saved| &saved == facility))
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "owned contact facility mapping no longer matches saved configuration",
                ));
            }
            config
                .disabled
                .insert((facility.wss_url.clone(), ResourceUse::Signaling));
        } else if config.has_mqtt_mapping_for(&url) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "unmapped contact cannot disable a saved MQTT facility",
            ));
        }
        config
            .disabled
            .insert((url.to_string(), ResourceUse::Signaling));
        Ok(config)
    }

    pub fn mqtt_diagnostics(&self) -> Vec<(String, bool, u64, u64)> {
        self.mqtt
            .iter()
            .map(|transport| transport.diagnostics())
            .collect()
    }

    /// Resolve and transact only a configured, permitted TCP observer. Success
    /// retains the query connection until a replacement query or endpoint close.
    pub async fn observe_tcp_stun(
        &self,
        observer: &iroh::RelayUrl,
    ) -> std::io::Result<TcpStunObservation> {
        let family = if matches!(observer.host(), Some(url::Host::Ipv6(_))) {
            iroh::endpoint::ObservationFamily::Ipv6
        } else {
            iroh::endpoint::ObservationFamily::Ipv4
        };
        self.observe_tcp_stun_for_family(observer, family).await
    }

    /// Observe the configured observer on the TCP listener of the selected family.
    pub async fn observe_tcp_stun_for_family(
        &self,
        observer: &iroh::RelayUrl,
        family: iroh::endpoint::ObservationFamily,
    ) -> std::io::Result<TcpStunObservation> {
        use std::io;
        if observer.scheme() != "stun+tcp"
            || !self
                .config
                .allows(observer.as_str(), ResourceUse::Observation)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "TCP STUN resource denied",
            ));
        }
        let origin = resource_origin(observer.as_str())
            .ok_or_else(|| io::Error::other("invalid TCP STUN origin"))?;
        let transport = self.tcp.as_ref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::Unsupported, "no configured TCP transport")
        })?;
        let result =
            crate::tcp_observation::observe_for_family(&self.endpoint, transport, observer, family)
                .await?;
        let stream = std::sync::Arc::new(result.stream);
        let observation = TcpStunObservation {
            observer: observer.clone(),
            destination: result.destination,
            listener: result.listener,
            local_addr: result.local_addr,
            mapped: result.mapped,
            observed_at: result.observed_at,
            valid_until: result.observed_at + Duration::from_secs(40),
            stream: std::sync::Arc::downgrade(&stream),
            endpoint: self.endpoint.clone(),
            generation: result.generation,
            request: result.request.clone(),
        };
        if !observation.is_fresh() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "TCP STUN query superseded",
            ));
        }
        transport.retain_observation(&format!("{origin}/{family:?}"), &result.request, stream)?;
        Ok(observation)
    }

    /// Public contact address including explicitly configured direct TCP.
    /// Signaling-only custom addresses are not advertised as data candidates.
    pub fn addr(&self) -> iroh::EndpointAddr {
        let mut address = self.endpoint.addr();
        address.addrs.extend(
            self.endpoint
                .custom_addrs()
                .into_iter()
                .filter(|addr| {
                    (addr.id() == crate::tcp_transport::DATA_TRANSPORT_ID
                        || (self.member_relay.is_none()
                            && addr.id() == crate::member_transport::DATA_TRANSPORT_ID))
                        && self.config.allows_custom(addr)
                })
                .map(iroh::TransportAddr::Custom),
        );
        address
    }

    /// Actual local TCP listener addresses bound by the direct TCP transport.
    pub fn tcp_listen_addrs(&self) -> Vec<std::net::SocketAddr> {
        self.tcp.as_ref().map_or_else(
            Vec::new,
            crate::tcp_transport::TcpTransport::bound_socket_addrs,
        )
    }

    /// Candidate eligibility for an existing member data connection. Unknown
    /// custom/signaling carriers are never promoted by the repair coordinator.
    pub(crate) fn allows_data_path(&self, path: &iroh::TransportAddr) -> bool {
        match path {
            iroh::TransportAddr::Ip(_) => !self.config.udp_direct_disabled,
            iroh::TransportAddr::Relay(url) => {
                self.config.allows(url.as_str(), ResourceUse::DataRelay)
            }
            iroh::TransportAddr::Custom(address) => {
                if address.id() == crate::member_transport::DATA_TRANSPORT_ID
                    && let Some(relay) = &self.member_relay
                {
                    return relay.transport.permits_address(address);
                }
                matches!(
                    address.id(),
                    crate::tcp_transport::DATA_TRANSPORT_ID
                        | crate::member_transport::DATA_TRANSPORT_ID
                ) && self.config.allows_custom(address)
            }
            _ => false,
        }
    }

    pub(crate) fn member_path_classifier(
        &self,
    ) -> impl Fn(&iroh::TransportAddr) -> Option<crate::path_selection::MemberPathKind> + '_ {
        #[cfg(feature = "rtc-probe")]
        let rtc = self.rtc.is_some();
        #[cfg(not(feature = "rtc-probe"))]
        let rtc = false;
        let carriers = crate::path_selection::CarrierClasses::native(rtc);
        move |path| {
            let allowed = match path {
                iroh::TransportAddr::Custom(address)
                    if address.id() != crate::member_transport::DATA_TRANSPORT_ID =>
                {
                    self.config.allows_custom(address)
                }
                _ => self.allows_data_path(path),
            };
            allowed.then(|| carriers.classify(path)).flatten()
        }
    }

    pub(crate) fn allows_restricted_contact(&self, address: &iroh_base::CustomAddr) -> bool {
        self.config.allows_member_contact_carrier(address)
    }

    /// A bounded contact attempt, independent of the resource startup snapshot.
    pub fn with_contact_timeout(mut self, timeout: Duration) -> Result<Self, std::io::Error> {
        Self::validate_contact_timeout(timeout)?;
        self.endpoint = self.endpoint.clone().with_admission_timeout(timeout)?;
        self.timeout = timeout;
        Ok(self)
    }

    pub(crate) fn validate_contact_timeout(timeout: Duration) -> Result<(), std::io::Error> {
        if timeout.is_zero() || timeout > crate::connection_budget::MAX {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "contact timeout must be greater than zero and at most 60 seconds",
            ));
        }
        Ok(())
    }

    pub async fn connect(
        &self,
        target: iroh::EndpointAddr,
        alpn: &[u8],
    ) -> Result<iroh::endpoint::Connection, ResourceContactError> {
        let (connection, attempt) = self
            .connect_data_attempt(
                target,
                alpn,
                ContactClass::Foreground,
                self.contact_deadline(),
            )
            .await?;
        attempt.succeeded();
        Ok(connection)
    }

    pub(crate) async fn connect_data_attempt(
        &self,
        target: iroh::EndpointAddr,
        alpn: &[u8],
        class: ContactClass,
        deadline: n0_future::time::Instant,
    ) -> Result<(iroh::endpoint::Connection, ContactAttempt), ResourceContactError> {
        let (delivery, attempt) = self
            .connect_attempt(target, alpn, class, false, deadline, None)
            .await?;
        let connection = delivery
            .business()
            .map_err(|error| attempt.failed(error.to_string()))?;
        Ok((connection, attempt))
    }

    pub(crate) fn connect_member(
        &self,
        target: iroh::EndpointAddr,
        deadline: tokio::time::Instant,
    ) -> impl std::future::Future<Output = std::io::Result<iroh::endpoint::MemberConnection>> + Send + '_
    {
        self.connect_member_with_class(target, deadline, ContactClass::Foreground, None)
    }

    pub(crate) async fn connect_member_observed(
        &self,
        target: iroh::EndpointAddr,
        deadline: tokio::time::Instant,
        observe: &mut (dyn FnMut(iroh::endpoint::MemberAcquisition) + Send),
    ) -> std::io::Result<iroh::endpoint::MemberConnection> {
        self.connect_member_with_class(target, deadline, ContactClass::Foreground, Some(observe))
            .await
    }

    pub(crate) async fn connect_member_background(
        &self,
        target: iroh::EndpointAddr,
        deadline: tokio::time::Instant,
    ) -> std::io::Result<iroh::endpoint::MemberConnection> {
        let (_, gate) = self
            .member_fusion
            .as_ref()
            .ok_or(std::io::ErrorKind::Unsupported)?;
        if !gate.member_contact_allowed(target.id) {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        let attempt = self
            .begin_contact_attempt_until(target.id, ContactClass::Standby, deadline.into())
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::WouldBlock, error))?;
        let result = self
            .connect_member_with_class(target, deadline, ContactClass::Standby, None)
            .await;
        match &result {
            Ok(_) => attempt.succeeded(),
            Err(error) => {
                attempt.failed(error.to_string());
            }
        }
        result
    }

    pub(crate) fn maintenance_policy(&self) -> &crate::maintenance_policy::MaintenancePolicy {
        &self.config.maintenance
    }

    pub(crate) fn install_member_session_handler(
        &self,
        handler: impl Fn(&iroh::endpoint::MemberConnection) + Send + Sync + 'static,
    ) {
        *self.member_session_installer.lock().unwrap() = Some(std::sync::Arc::new(handler));
    }

    pub(crate) fn clear_member_session_handler(&self) {
        *self.member_session_installer.lock().unwrap() = None;
    }

    fn ensure_member_session_mounted(&self, connection: &iroh::endpoint::MemberConnection) {
        let installer = self.member_session_installer.lock().unwrap().clone();
        if let Some(installer) = installer {
            installer(connection);
        }
    }

    pub(crate) fn schedule_member_contact_observation(
        &self,
        connection: iroh::endpoint::MemberConnection,
        label: &'static str,
    ) {
        let Some(contacts) = self.member_contacts.clone() else {
            return;
        };
        let peer = connection.remote_id();
        self.contact_observations
            .enqueue_with(peer, connection, move |connection| {
                let contacts = contacts.clone();
                async move {
                    if let Err(error) = contacts.observe_member(&connection).await {
                        tracing::warn!(%error, "{label}");
                        eprintln!("{label}: {error}");
                    }
                }
            });
    }

    async fn connect_member_with_class(
        &self,
        target: iroh::EndpointAddr,
        deadline: tokio::time::Instant,
        class: ContactClass,
        observe: Option<&mut (dyn FnMut(iroh::endpoint::MemberAcquisition) + Send)>,
    ) -> std::io::Result<iroh::endpoint::MemberConnection> {
        let deadline = deadline.min(tokio::time::Instant::now() + self.timeout);
        let (owner, gate) = self
            .member_fusion
            .as_ref()
            .ok_or(std::io::ErrorKind::Unsupported)?;
        // Bound caller waiting across contact-cache candidate reads, reuse and
        // dialing. Post-qualification contact persistence runs asynchronously
        // off the delivery path so slow cache writes never time out a ready session.
        tokio::select! {
            biased;
            _ = gate.member_contact_ended(target.id) => Err(std::io::ErrorKind::PermissionDenied.into()),
            _ = tokio::time::sleep_until(deadline) => Err(std::io::ErrorKind::TimedOut.into()),
            result = self.connect_member_routes_until(owner, target, deadline, class, observe) => result,
        }
    }

    async fn connect_member_routes_until(
        &self,
        owner: &iroh::endpoint::MemberFusionEndpoint,
        target: iroh::EndpointAddr,
        deadline: tokio::time::Instant,
        class: ContactClass,
        mut observe: Option<&mut (dyn FnMut(iroh::endpoint::MemberAcquisition) + Send)>,
    ) -> std::io::Result<iroh::endpoint::MemberConnection> {
        let reused = match &mut observe {
            Some(observe) => {
                owner
                    .reuse_observed_until(target.id, deadline, *observe)
                    .await?
            }
            None => owner.reuse_until(target.id, deadline).await?,
        };
        if let Some(connection) = reused {
            let restricted = self.restricted_member_contacts(&target.addrs);
            if !restricted.is_empty() {
                connection.learn_repair_contacts(restricted);
            }
            let _ = tokio::time::timeout_at(deadline, owner.learn_path_candidates(target)).await;
            self.ensure_member_session_mounted(&connection);
            return Ok(connection);
        }
        use iroh::endpoint::MemberDialSource;
        let peer = target.id;
        let mut candidates = self.contact_candidates(target).await?;
        let restricted =
            self.restricted_member_contacts(candidates.iter().map(|(address, _)| address));
        candidates.retain(|(address, _)| self.allows_data_path(address));
        if !self.config.udp_direct_disabled
            && let Some(info) = self.endpoint.remote_info(peer).await
        {
            candidates.extend(
                info.addrs()
                    .filter(|entry| {
                        entry.addr().is_ip()
                            && matches!(entry.usage(), iroh::endpoint::TransportAddrUsage::Active)
                    })
                    .map(|entry| (entry.addr().clone(), MemberDialSource::Active)),
            );
        }
        use n0_watcher::Watcher;
        let local = self.endpoint.home_relay_status().get();
        let mut fallbacks: Vec<_> = self.config.relay_map(ResourceUse::DataRelay)?.urls();
        fallbacks.sort_by_key(|url| {
            !local
                .iter()
                .any(|status| status.is_connected() && status.url() == url)
        });
        use crate::connection_coordinator::{AttemptRole, connection_diagnostic::AttemptLog};
        let log = AttemptLog::new(AttemptRole::Initiator, "member_fusion")
            .with_round(1)
            .with_peer(peer);
        let backoff = self.backoff.clone();
        let (target, routes) =
            iroh::endpoint::MemberDialOptions::from_candidates(peer, candidates, fallbacks);
        let routes = routes
            .with_restricted_contacts(restricted.clone())
            .with_diagnostic_attempt(log.local_id)
            .with_identity_diagnostics(move |(_, route), peer, stable_id| {
                let mut route_log = log;
                route_log.route_phase_id = Some(route);
                route_log.original = Some(stable_id);
                route_log.event("quic-identity", "confirmed", serde_json::json!({"peer":peer}));
            })
            .with_route_diagnostics(move |route, deadline| {
                let hint = match route {
                    iroh::TransportAddr::Ip(address) => serde_json::json!({"kind":"ip","address":address}),
                    iroh::TransportAddr::Relay(url) => serde_json::json!({
                        "kind":"relay","host":url.host_str(),"port":url.port_or_known_default()
                    }),
                    iroh::TransportAddr::Custom(addr) => serde_json::json!({
                        "kind":"custom","transportId":addr.id().to_string()
                    }),
                    _ => serde_json::json!({"kind":"unknown"}),
                };
                let phase = log.phase("route-dial", serde_json::json!({
                    "routeMode":"explicit",
                    "routeHints":[hint],
                    "budgetMs":deadline.saturating_duration_since(tokio::time::Instant::now()).as_millis() as u64,
                }));
                ((log.local_id, phase.id()), |result| match result {
                    Ok(stable_id) => phase.finish_with("succeeded", serde_json::json!({
                        "qualifiedStableId":stable_id
                    })),
                    Err(error) => {
                        use std::io::ErrorKind;
                        let reason = match error {
                            ErrorKind::PermissionDenied => "admission",
                            ErrorKind::InvalidData => "wrong_identity",
                            ErrorKind::InvalidInput => "protocol",
                            ErrorKind::WouldBlock => "busy",
                            ErrorKind::Unsupported => "protocol_unsupported",
                            ErrorKind::TimedOut => "deadline",
                            _ => "transport",
                        };
                        phase.finish_with("failed", serde_json::json!({"reason":reason}));
                    }
                })
            });
        let routes = if class == ContactClass::Foreground {
            routes.with_contact_budget(move |peer, deadline| {
                let attempt =
                    ContactAttempt::begin(&backoff, peer, ContactClass::Foreground, deadline)
                        .map_err(|error| {
                            std::io::Error::new(std::io::ErrorKind::WouldBlock, error)
                        })?;
                Ok(move |result: &std::io::Result<()>| match result {
                    Ok(()) => attempt.succeeded(),
                    Err(error) => {
                        attempt.failed(error.to_string());
                    }
                })
            })
        } else {
            // The background owner reserves the whole dial, including relay
            // failures. Restricted fallback is part of that same operation.
            routes
        };
        let routes = if self.config.udp_direct_disabled {
            routes
        } else {
            routes.with_ip_discovery()
        };
        let routes = if let Some(candidates) = self
            .member_relay
            .as_ref()
            .and_then(|relay| relay.transport.candidates(peer))
        {
            use futures_util::StreamExt;
            routes.with_relay_candidates(candidates.boxed())
        } else {
            routes
        };
        let cancellation = tokio_util::sync::CancellationToken::new();
        let connection = match observe {
            Some(observe) => {
                owner
                    .connect_with_routes_observed_until(
                        target,
                        routes,
                        deadline,
                        &cancellation,
                        observe,
                    )
                    .await?
            }
            None => {
                owner
                    .connect_with_routes_until(target, routes, deadline, &cancellation)
                    .await?
            }
        };
        if !restricted.is_empty() {
            connection.learn_repair_contacts(restricted);
        }
        self.ensure_member_session_mounted(&connection);
        self.schedule_member_contact_observation(
            connection.clone(),
            "could not save member data path",
        );
        Ok(connection)
    }

    fn restricted_member_contacts<'a>(
        &self,
        addresses: impl IntoIterator<Item = &'a iroh::TransportAddr>,
    ) -> Vec<iroh_base::CustomAddr> {
        let contacts: BTreeSet<_> = addresses
            .into_iter()
            .filter_map(|route| match route {
                iroh::TransportAddr::Custom(address)
                    if self.config.allows_member_contact_carrier(address) =>
                {
                    Some(address.clone())
                }
                _ => None,
            })
            .collect();
        let mut contacts: Vec<_> = contacts.into_iter().collect();
        contacts.sort_by_key(|address| match address.id() {
            crate::member_transport::TRANSPORT_ID => 0,
            crate::mqtt_datagram::TRANSPORT_ID => 1,
            _ => 2,
        });
        contacts
    }

    async fn contact_candidates(
        &self,
        mut target: iroh::EndpointAddr,
    ) -> std::io::Result<Vec<(iroh::TransportAddr, iroh::endpoint::MemberDialSource)>> {
        if let Some(known) = self.contacts.get_endpoint_info(target.id) {
            target.addrs.extend(known.into_endpoint_addr().addrs);
        }
        let mut candidates: Vec<_> = target
            .addrs
            .into_iter()
            .map(|address| (address, iroh::endpoint::MemberDialSource::Hint))
            .collect();
        if let Some(contacts) = &self.member_contacts {
            candidates.extend(contacts.candidates(target.id).await?);
        }
        Ok(candidates)
    }

    fn add_configured_relays(&self, target: &mut iroh::EndpointAddr) -> std::io::Result<()> {
        if !target
            .addrs
            .iter()
            .any(|addr| matches!(addr, iroh::TransportAddr::Relay(_)))
        {
            target.addrs.extend(
                self.config
                    .relay_map(ResourceUse::DataRelay)?
                    .urls::<Vec<_>>()
                    .into_iter()
                    .map(iroh::TransportAddr::Relay),
            );
        }
        Ok(())
    }

    /// Establish a control-only protocol while preserving the shared contact budget.
    pub async fn connect_control(
        &self,
        target: iroh::EndpointAddr,
        alpn: &[u8],
    ) -> Result<crate::control_protocol::ControlOwner, ResourceContactError> {
        let (delivery, attempt) = self
            .connect_attempt(
                target,
                alpn,
                ContactClass::Foreground,
                true,
                self.contact_deadline(),
                None,
            )
            .await?;
        let connection = delivery
            .control()
            .map_err(|error| attempt.failed(error.to_string()))?;
        attempt.succeeded();
        Ok(connection)
    }

    /// Recovery is not complete merely because QUIC admitted the peer. Keep
    /// prior protocol failures until the coordinator verifies/saves its scope.
    pub(crate) async fn connect_for_recovery(
        &self,
        target: iroh::EndpointAddr,
        alpn: &[u8],
        class: ContactClass,
    ) -> Result<
        (
            crate::connection_coordinator::ConnectionDelivery,
            ContactAttempt,
        ),
        ResourceContactError,
    > {
        self.connect_attempt(
            target,
            alpn,
            class,
            alpn == crate::network_recovery::RECOVERY_REPLICA_ALPN,
            self.contact_deadline(),
            None,
        )
        .await
    }

    pub(crate) async fn connect_control_attempt(
        &self,
        target: iroh::EndpointAddr,
        alpn: &[u8],
        class: ContactClass,
    ) -> Result<(crate::control_protocol::ControlOwner, ContactAttempt), ResourceContactError> {
        let (delivery, attempt) = self
            .connect_attempt(target, alpn, class, true, self.contact_deadline(), None)
            .await?;
        let control = delivery
            .control()
            .map_err(|error| attempt.failed(error.to_string()))?;
        Ok((control, attempt))
    }

    pub(crate) async fn connect_migration(
        &self,
        target: iroh::EndpointAddr,
        alpn: &'static [u8],
        gate: &crate::admission_gate::AdmissionGate,
        control_only: bool,
    ) -> Result<
        (
            crate::connection_coordinator::ConnectionDelivery,
            ContactAttempt,
        ),
        ResourceContactError,
    > {
        let context = std::sync::Arc::new(
            crate::connection_coordinator::MigrationWireContext::new(target.id, alpn, gate),
        );
        self.connect_attempt(
            target,
            alpn,
            ContactClass::Background,
            control_only,
            self.contact_deadline(),
            Some(context),
        )
        .await
    }

    /// An invitation may introduce facilities that the active endpoint does
    /// not own. An outbound-only preparation endpoint may use those origins,
    /// but must never register this identity on an active relay or broker.
    pub(crate) fn additional_migration_facilities(
        &self,
        mut target: ResourceConfig,
    ) -> Option<ResourceConfig> {
        let active = self
            .config
            .replacement
            .as_ref()
            .unwrap_or(&self.config.defaults.resources);
        let facilities: Vec<_> = target
            .replacement
            .as_ref()
            .unwrap_or(&target.defaults.resources)
            .iter()
            .filter_map(|resource| {
                let mut additional = resource.clone();
                additional.uses.retain(|usage| {
                    matches!(usage, ResourceUse::DataRelay | ResourceUse::Signaling)
                        && target.allows(&resource.url, *usage)
                        && !active.iter().any(|saved| {
                            same_contact_origin(&saved.url, &resource.url)
                                && self.config.allows(&saved.url, *usage)
                        })
                });
                (!additional.uses.is_empty()).then_some(additional)
            })
            .collect();
        if facilities.is_empty() {
            return None;
        }
        target.replacement = Some(facilities);
        target.lan_discovery = LanDiscovery::Disabled;
        target.port_mapping = PortMapping::Disabled;
        // Direct paths can be reached from destination-only signaling without
        // competing for the active application's explicit TCP listen port.
        target.tcp_listen = None;
        target.member_data_relay_disabled = true;
        Some(target)
    }

    async fn connect_attempt(
        &self,
        target: iroh::EndpointAddr,
        alpn: &[u8],
        class: ContactClass,
        control_only: bool,
        deadline: n0_future::time::Instant,
        migration: Option<std::sync::Arc<crate::connection_coordinator::MigrationWireContext>>,
    ) -> Result<
        (
            crate::connection_coordinator::ConnectionDelivery,
            ContactAttempt,
        ),
        ResourceContactError,
    > {
        use crate::connection_coordinator::{AttemptContext, ConnectError, SessionPurpose};
        let purpose = SessionPurpose::from_alpn(alpn);
        let attempt = self.begin_contact_attempt_until(target.id, class, deadline)?;
        let peer = target.id;
        let candidates = tokio::time::timeout(
            deadline.saturating_duration_since(n0_future::time::Instant::now()),
            self.contact_candidates(target),
        )
        .await
        .map_err(|_| {
            let failure = attempt.failed("bounded contact attempt timed out".into());
            if purpose == Some(SessionPurpose::AdmissionRequest) {
                ResourceContactError::PathBudget(ConnectError::DeadlineExceeded)
            } else {
                failure
            }
        })?
        .map_err(|error| attempt.failed(error.to_string()))?;
        let mut target = iroh::EndpointAddr::new(peer)
            .with_addrs(candidates.into_iter().map(|(address, _)| address));
        target.addrs.retain(|addr| match addr {
            iroh::TransportAddr::Relay(url) => {
                self.config.allows(url.as_str(), ResourceUse::DataRelay)
            }
            iroh::TransportAddr::Custom(addr) => self.config.allows_custom(addr),
            _ => true,
        });
        let race_relays = purpose == Some(SessionPurpose::MemberBusiness) && !control_only;
        // The member business coordinator gives the peer's addresses a head
        // start over locally configured rendezvous hints.
        if !race_relays {
            self.add_configured_relays(&mut target)?;
        }
        if purpose.is_some() {
            let mut coordinator = self.coordinator().with_migration(
                migration.map(|context| context as std::sync::Arc<dyn std::any::Any + Send + Sync>),
            );
            if race_relays {
                use n0_watcher::Watcher;
                let current = self.endpoint.home_relay_status().get();
                let mut fallbacks: Vec<_> = self.config.relay_map(ResourceUse::DataRelay)?.urls();
                fallbacks.sort_by_key(|url| {
                    !current
                        .iter()
                        .any(|status| status.is_connected() && status.url() == url)
                });
                coordinator = coordinator.with_member_relay_fallbacks(
                    fallbacks
                        .into_iter()
                        .map(iroh::TransportAddr::Relay)
                        .collect(),
                );
            }
            let result = coordinator
                .connect_delivery(
                    target,
                    alpn,
                    AttemptContext::new(deadline, tokio_util::sync::CancellationToken::new()),
                    control_only,
                )
                .await;
            return match result {
                Ok(connection) => Ok((connection, attempt)),
                Err(
                    error @ (ConnectError::PathDeferred { .. } | ConnectError::LocalNatBudget(_)),
                ) => Err(ResourceContactError::PathBudget(error)),
                Err(error @ ConnectError::DeadlineExceeded)
                    if purpose == Some(SessionPurpose::AdmissionRequest) =>
                {
                    attempt.failed(error.to_string());
                    Err(ResourceContactError::PathBudget(error))
                }
                Err(error) => Err(attempt.failed(error.to_string())),
            };
        }
        let mut options = iroh::endpoint::ConnectOptions::new().with_caller_deadline(deadline);
        if alpn == crate::clipboard::CLIPBOARD_ALPNS[0] {
            options = options.with_additional_alpns(
                crate::clipboard::CLIPBOARD_ALPNS[1..]
                    .iter()
                    .map(|alpn| alpn.to_vec())
                    .collect(),
            );
        }
        if let Some(context) = migration {
            options = options.with_application_context(context);
        }
        let cause = match tokio::time::timeout(
            deadline.saturating_duration_since(n0_future::time::Instant::now()),
            async {
                if control_only {
                    use crate::control_protocol::OwnedControl;
                    let c = self
                        .endpoint
                        .connect_control_with_opts(target, alpn, options)
                        .await
                        .map_err(|e| e.to_string())?
                        .await
                        .map_err(|e| e.to_string())?;
                    Ok(crate::connection_coordinator::ConnectionDelivery::Control(
                        std::sync::Arc::new(c).retain_control(),
                    ))
                } else {
                    self.endpoint
                        .connect_with_opts(target, alpn, options)
                        .await
                        .map_err(|e| e.to_string())?
                        .await
                        .map(crate::connection_coordinator::ConnectionDelivery::Business)
                        .map_err(|e| e.to_string())
                }
            },
        )
        .await
        {
            Ok(Ok(connection)) => return Ok((connection, attempt)),
            Ok(Err(error)) => error,
            Err(_) => "bounded contact attempt timed out".to_owned(),
        };
        Err(attempt.failed(cause))
    }

    pub(crate) fn add_recovery_responders(
        &mut self,
        responders: impl IntoIterator<Item = (String, crate::mqtt_discovery::LiveResponder)>,
    ) {
        self.responders
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(responders);
    }

    /// Retire standing discovery tasks for every spelling of this physical
    /// contact origin, while retaining the responder keys' legacy wire tags.
    /// Lookup permission and tasks belonging to other origins remain unchanged.
    pub(crate) async fn retire_recovery_origin(
        &self,
        resource: &iroh::RelayUrl,
    ) -> std::io::Result<()> {
        let origin = resource_origin(resource.as_str())
            .ok_or_else(|| std::io::Error::other("owned discovery origin invalid"))?;
        let retiring = {
            let mut responders = self
                .responders
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (retiring, remaining): (Vec<_>, Vec<_>) = std::mem::take(&mut *responders)
                .into_iter()
                .partition(|(owned, _)| same_contact_origin(owned, &origin));
            *responders = remaining;
            retiring
        }; // Release the synchronous ownership lock before any await.
        for (_, responder) in &retiring {
            responder.cancel();
        }
        let mut first_error = None;
        for (_, responder) in retiring {
            if let Err(error) = responder.retire().await {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub(crate) fn recovery_origins(&self) -> Vec<iroh::RelayUrl> {
        self.config
            .raw_mqtt_resources()
            .into_iter()
            .filter(|url| self.config.allows(url.as_str(), ResourceUse::Lookup))
            .filter(|url| {
                !self.contact_listeners.iter().any(|listener| {
                    listener.status().phase
                        == crate::contact_listener::ContactListenerPhase::Stopped
                        && same_contact_origin(url.as_str(), listener.resource_url().as_str())
                })
            })
            .take(4)
            .collect()
    }

    pub(crate) fn recovery_udp_allowed(&self) -> bool {
        !self.config.udp_direct_disabled
    }

    /// Reserve the existing per-peer contact budget for one whole operation.
    /// The guard is intentionally separate from `connect`: active improvement
    /// must not re-enter `ResourceEndpoint::connect` and contend with itself.
    pub(crate) fn begin_contact_attempt(
        &self,
        id: iroh::EndpointId,
        class: ContactClass,
    ) -> Result<(n0_future::time::Instant, ContactAttempt), ResourceContactError> {
        let deadline = self.contact_deadline();
        Ok((
            deadline,
            self.begin_contact_attempt_until(id, class, deadline)?,
        ))
    }

    /// Share this quota while an explicit operation supplies its own clock.
    /// The background contact timeout does not replace a caller's remainder.
    pub(crate) fn begin_contact_attempt_until(
        &self,
        id: iroh::EndpointId,
        class: ContactClass,
        deadline: n0_future::time::Instant,
    ) -> Result<ContactAttempt, ResourceContactError> {
        ContactAttempt::begin(&self.backoff, id, class, deadline)
    }

    /// Whole-operation ceiling owned by this existing resource budget.
    pub(crate) fn contact_deadline(&self) -> n0_future::time::Instant {
        self.contact_deadline_from(n0_future::time::Instant::now())
    }

    pub(crate) fn contact_deadline_from(
        &self,
        started: n0_future::time::Instant,
    ) -> n0_future::time::Instant {
        started + self.timeout
    }

    pub(crate) fn remember(&self, target: iroh::EndpointAddr, class: ContactClass) {
        if self
            .contacts
            .get_endpoint_info(target.id)
            .map(|info| info.into_endpoint_addr())
            .as_ref()
            != Some(&target)
        {
            self.reset_contact(target.id, class);
            self.reset_contact(target.id, ContactClass::Standby);
        }
        self.contacts.set_endpoint_info(target);
    }

    pub(crate) fn reset_contact(&self, id: iroh::EndpointId, class: ContactClass) {
        if let Some(state) = self
            .backoff
            .lock()
            .expect("contact budget")
            .get_mut(&(id, class))
        {
            state.reset();
        }
    }

    pub(crate) fn member_retry_after(&self, id: iroh::EndpointId, cause: String) -> Duration {
        let mut states = self.backoff.lock().expect("contact budget");
        let state = states.entry((id, ContactClass::Foreground)).or_default();
        if let Some(delay) = state
            .retry_at
            .and_then(|at| at.checked_duration_since(Instant::now()))
        {
            return delay;
        }
        match state.failed(cause) {
            ResourceContactError::TemporarilyUnreachable { retry_after, .. } => retry_after,
            _ => unreachable!("contact failure returns its existing retry interval"),
        }
    }

    pub(crate) fn contact_ready(&self, id: iroh::EndpointId, class: ContactClass) -> bool {
        self.backoff
            .lock()
            .expect("contact budget")
            .get(&(id, class))
            .is_none_or(|state| {
                !state.in_flight && state.retry_at.is_none_or(|at| at <= Instant::now())
            })
    }

    pub(crate) async fn stop_contact(&self) {
        for listener in &self.contact_listeners {
            let _ = listener.shutdown().await;
        }
    }

    pub async fn close(self) {
        self.stop_contact().await;
        self.endpoint.close().await;
    }
}

impl Drop for ResourceEndpoint {
    fn drop(&mut self) {
        for (_, responder) in self
            .responders
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            responder.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ContactObservationQueue, MAX_PENDING_CONTACT_OBSERVATIONS, NonZeroU16, Resource,
        ResourceConfig, ResourceTable, ResourceUse, SignedResourceTable, SigningKey,
        resource_origin,
    };
    use std::time::Duration;

    #[test]
    fn qad_port_override_applies_only_to_permitted_observation() {
        let url = "https://127.0.0.1:8080/".parse::<iroh::RelayUrl>().unwrap();
        let baseline = iroh::RelayConfig::from(url.clone()).quic.unwrap().port;
        let mut config = ResourceConfig::with_defaults(ResourceTable {
            revision: 1,
            resources: vec![Resource {
                url: url.to_string(),
                uses: [ResourceUse::Observation, ResourceUse::DataRelay].into(),
                limitation: "loopback relay".into(),
            }],
        });
        config.observation_quic_ports.insert(
            resource_origin(url.as_str()).unwrap(),
            NonZeroU16::new(32222).unwrap(),
        );
        let json = serde_json::to_string(&config).unwrap();
        let mut config: ResourceConfig = serde_json::from_str(&json).unwrap();
        let observation = config.relay_map(ResourceUse::Observation).unwrap();
        assert_eq!(
            observation.get(&url).unwrap().quic.as_ref().unwrap().port,
            32222
        );
        let data = config.relay_map(ResourceUse::DataRelay).unwrap();
        assert_eq!(
            data.get(&url).unwrap().quic.as_ref().unwrap().port,
            baseline
        );
        config.disabled_uses.insert(ResourceUse::Observation);
        assert!(
            config
                .relay_map(ResourceUse::Observation)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn an_update_signed_by_an_untrusted_publisher_cannot_change_configuration() {
        let publisher = SigningKey::generate();
        let stranger = SigningKey::generate();
        let mut config = ResourceConfig::default();
        config.trusted_update_key = Some(publisher.verifying_key());
        config.disabled_uses.insert(ResourceUse::DataRelay);
        let before = config.clone();
        let proposed = ResourceTable {
            revision: 2,
            resources: vec![],
        };
        let forged = SignedResourceTable::sign(&stranger, &proposed).unwrap();
        assert_eq!(
            config.apply_signed_update(&forged).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(config, before);
    }

    #[test]
    fn tampering_and_signed_rollback_cannot_change_configuration() {
        let publisher = SigningKey::generate();
        let mut config = ResourceConfig::default();
        config.trusted_update_key = Some(publisher.verifying_key());
        config.disabled_uses.insert(ResourceUse::Signaling);
        let before = config.clone();
        let mut tampered = SignedResourceTable::sign(
            &publisher,
            &ResourceTable {
                revision: 2,
                resources: vec![],
            },
        )
        .unwrap();
        *tampered.statement.last_mut().unwrap() ^= 1;
        assert!(config.apply_signed_update(&tampered).is_err());
        assert_eq!(config, before);
        let rollback = SignedResourceTable::sign(
            &publisher,
            &ResourceTable {
                revision: 1,
                resources: vec![],
            },
        )
        .unwrap();
        assert!(config.apply_signed_update(&rollback).is_err());
        assert_eq!(config, before);
    }

    #[tokio::test]
    async fn contact_observation_queue_deduplicates_and_bounds_with_serial_backpressure() {
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };

        fn peer_id(seed: u16) -> iroh::EndpointId {
            let mut bytes = [0u8; 32];
            bytes[..2].copy_from_slice(&seed.to_be_bytes());
            iroh::SecretKey::from_bytes(&bytes).public()
        }

        let queue = Arc::new(ContactObservationQueue::<usize>::default());
        let gate = Arc::new(tokio::sync::Notify::new());
        let entered = Arc::new(tokio::sync::Notify::new());
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let processed = Arc::new(Mutex::new(Vec::new()));

        let make_runner = || {
            let gate = gate.clone();
            let entered = entered.clone();
            let in_flight = in_flight.clone();
            let max_in_flight = max_in_flight.clone();
            let processed = processed.clone();
            move |value: usize| {
                let gate = gate.clone();
                let entered = entered.clone();
                let in_flight = in_flight.clone();
                let max_in_flight = max_in_flight.clone();
                let processed = processed.clone();
                async move {
                    let active = in_flight.fetch_add(1, Ordering::AcqRel) + 1;
                    max_in_flight.fetch_max(active, Ordering::AcqRel);
                    if value == 0 {
                        entered.notify_one();
                        gate.notified().await;
                    }
                    processed.lock().unwrap().push(value);
                    in_flight.fetch_sub(1, Ordering::AcqRel);
                }
            }
        };

        // First item blocks inside worker; subsequent enqueues must return immediately.
        queue.enqueue_with(peer_id(0), 0, make_runner());
        entered.notified().await;

        // Same peer updated twice collapses to the latest value while worker is busy.
        let dup_peer = peer_id(1);
        queue.enqueue_with(dup_peer, 10, make_runner());
        queue.enqueue_with(dup_peer, 11, make_runner());
        assert_eq!(queue.state.lock().unwrap().latest.get(&dup_peer), Some(&11));

        // Burst beyond MAX_PENDING_CONTACT_OBSERVATIONS stays strictly bounded.
        for i in 2..(MAX_PENDING_CONTACT_OBSERVATIONS + 20) {
            queue.enqueue_with(peer_id(i as u16), i, make_runner());
        }
        assert_eq!(
            queue.state.lock().unwrap().latest.len(),
            MAX_PENDING_CONTACT_OBSERVATIONS
        );

        gate.notify_one();
        tokio::time::timeout(Duration::from_secs(2), async {
            while queue.state.lock().unwrap().worker_running {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("serial background worker drains bounded queue and exits");

        assert_eq!(max_in_flight.load(Ordering::Acquire), 1);
        let done = processed.lock().unwrap();
        assert_eq!(done.first(), Some(&0));
        assert!(!done.contains(&10), "stale duplicate must be coalesced");
        assert!(done.len() <= MAX_PENDING_CONTACT_OBSERVATIONS + 1);
    }
}

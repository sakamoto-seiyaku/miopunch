//! Startup resource configuration. Candidate provenance never grants permission.

#[cfg(test)]
#[path = "resource_permission_tests.rs"]
mod resource_permission_tests;

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU16;
use std::path::Path;
use std::time::{Duration, Instant};

use iroh::{RelayConfig, RelayMap, RelayUrl};
use miocube_core::maintenance_policy::{
    MEMBER_BUILD_LIMIT,
    standby::{Dial, RetryPolicy, Schedule},
};
use miocube_core::resource_origin::ResourceOrigin;
pub use miocube_core::resource_origin::ResourceUse;
use p2panda_core::{Signature, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use thiserror::Error;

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
/// Protocols are attempted in priority order: `PCP -> NAT-PMP -> UPnP`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct PortMapping {
    pub upnp: bool,
    pub pcp: bool,
    pub nat_pmp: bool,
}

impl PortMapping {
    /// Enable all three automatic port mapping protocols (product default for new nodes).
    pub const fn all() -> Self {
        Self {
            upnp: true,
            pcp: true,
            nat_pmp: true,
        }
    }

    /// Disable all automatic port mapping protocols (zero gateway packets).
    pub const fn disabled() -> Self {
        Self {
            upnp: false,
            pcp: false,
            nat_pmp: false,
        }
    }

    /// Returns whether at least one mapping protocol is enabled.
    pub const fn any_enabled(self) -> bool {
        self.upnp || self.pcp || self.nat_pmp
    }

    /// Converts to iroh's [`iroh::endpoint::PortmapperConfig`].
    pub const fn to_iroh(self) -> iroh::endpoint::PortmapperConfig {
        iroh::endpoint::PortmapperConfig::from_protocols(self.upnp, self.pcp, self.nat_pmp)
    }
}

impl<'de> Deserialize<'de> for PortMapping {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct ProtocolsWire {
            #[serde(default)]
            upnp: bool,
            #[serde(default)]
            pcp: bool,
            #[serde(default)]
            nat_pmp: bool,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Protocols(ProtocolsWire),
            Legacy(String),
        }
        match Wire::deserialize(deserializer)? {
            Wire::Protocols(ProtocolsWire { upnp, pcp, nat_pmp }) => Ok(Self { upnp, pcp, nat_pmp }),
            Wire::Legacy(s) if s == "Disabled" => Ok(Self::disabled()),
            Wire::Legacy(s) if s == "NatPmp" => Ok(Self::all()),
            Wire::Legacy(other) => Err(serde::de::Error::unknown_variant(
                &other,
                &["Disabled", "NatPmp", "{ upnp, pcp, nat_pmp }"],
            )),
        }
    }
}

/// Live router port-mapping state for one transport (UDP or TCP).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PortMappingTransportStatus {
    pub active_protocol: Option<iroh::endpoint::PortmapperProtocol>,
    pub external_addr: Option<std::net::SocketAddr>,
}

impl From<iroh::endpoint::PortmapperStatus> for PortMappingTransportStatus {
    fn from(status: iroh::endpoint::PortmapperStatus) -> Self {
        Self {
            active_protocol: status.active_protocol,
            external_addr: status.external_address.map(std::net::SocketAddr::V4),
        }
    }
}

impl From<PortMappingTransportStatus> for miocube_types::host_ipc::PortMappingTransportStatusDto {
    fn from(status: PortMappingTransportStatus) -> Self {
        Self {
            active_protocol: status.active_protocol.map(|protocol| match protocol {
                iroh::endpoint::PortmapperProtocol::Pcp => {
                    miocube_types::host_ipc::PortMappingProtocolDto::Pcp
                }
                iroh::endpoint::PortmapperProtocol::NatPmp => {
                    miocube_types::host_ipc::PortMappingProtocolDto::NatPmp
                }
                iroh::endpoint::PortmapperProtocol::Upnp => {
                    miocube_types::host_ipc::PortMappingProtocolDto::Upnp
                }
            }),
            external_addr: status.external_addr.map(|addr| addr.to_string()),
        }
    }
}

/// Combined saved port-mapping configuration and live UDP/TCP lease state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PortMappingRuntimeStatus {
    pub config: PortMapping,
    pub udp: PortMappingTransportStatus,
    pub tcp: PortMappingTransportStatus,
}

impl From<PortMappingRuntimeStatus> for miocube_types::host_ipc::PortMappingStatusDto {
    fn from(status: PortMappingRuntimeStatus) -> Self {
        Self {
            config: miocube_types::host_ipc::PortMappingConfigDto {
                upnp: status.config.upnp,
                pcp: status.config.pcp,
                nat_pmp: status.config.nat_pmp,
            },
            udp: status.udp.into(),
            tcp: status.tcp.into(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ResourceTable {
    pub revision: u64,
    pub resources: Vec<Resource>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum DirectIpFamily {
    #[default]
    Dual,
    Ipv4Only,
    Ipv6Only,
}

impl DirectIpFamily {
    pub fn allows_socket_addr(self, addr: &std::net::SocketAddr) -> bool {
        match self {
            Self::Dual => true,
            Self::Ipv4Only => addr.is_ipv4(),
            Self::Ipv6Only => addr.is_ipv6(),
        }
    }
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
    /// Native UDP listener port override (`None` = OS ephemeral port `0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub udp_listen_port: Option<NonZeroU16>,
    /// Native TCP listener override. The default listens on each available IP family.
    #[serde(default)]
    pub tcp_listen: Option<std::net::SocketAddr>,
    /// In-memory relay bearer tokens keyed by canonical `resource_origin` (never written to plaintext JSON).
    #[serde(skip)]
    pub relay_auth_tokens: BTreeMap<String, zeroize::Zeroizing<String>>,
    /// In-memory backup side-channel signaling entries exported into invitations.
    #[serde(skip)]
    pub bootstrap_signaling: Vec<crate::client_invitation::BootstrapSignaling>,
    /// Shared live hot-reload override updated atomically without reparsing on every packet send.
    #[doc(hidden)]
    #[serde(skip)]
    pub live_override: LiveResourceOverride,
    /// Observation origin to optional per-family dial IPs. Omitted families use DNS.
    #[serde(default)]
    pub observation_addresses: BTreeMap<String, iroh::endpoint::ObservationDialAddresses>,
    /// UDP QAD ports by observation origin. Independent of the URL's HTTP port.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub observation_quic_ports: BTreeMap<String, NonZeroU16>,
    /// Ordered HTTPS observation URLs projected from network access policy
    /// (e.g. `https://observe.jasper1024.com`). Kept separate from QAD
    /// `relay_map(ResourceUse::Observation)` so port-7842 QAD probes are never
    /// sent to port-443 HTTPS observers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub https_observers: Vec<String>,
    #[serde(default)]
    pub udp_direct_disabled: bool,
    /// Direct peer TCP is independent of auxiliary relay permission.
    #[serde(default)]
    pub tcp_direct_disabled: bool,
    /// Optional restriction of direct UDP/TCP transports to one IP family.
    /// `Dual` (default) leaves standard dual-stack behavior completely untouched.
    #[serde(default)]
    pub direct_ip_family: DirectIpFamily,
    /// Optional restriction of direct UDP/TCP candidate/path permission to `Public`
    /// global-unicast addresses only (used by `miocube-netlab --public-only` to test
    /// public NAT traversal while corporate VPN / LAN remain active).
    #[serde(default)]
    pub direct_public_only: bool,
    /// Forbid ordinary-member data circuits independently of signaling.
    #[serde(default)]
    pub member_data_relay_disabled: bool,
    /// Forbid member-assisted FIND signaling independently of data relay.
    #[serde(default)]
    pub member_signaling_disabled: bool,
    /// 0-based `policy.signaling` external group index of the highest enabled MQTT/IRC side channel.
    #[serde(skip)]
    pub side_channel_signaling_rank: Option<usize>,
    /// Unified 0-based `policy.signaling` table ranks across all 4 signaling kinds.
    #[serde(skip)]
    pub member_signaling_table_rank: Option<usize>,
    #[serde(skip)]
    pub iroh_signaling_table_rank: Option<usize>,
    #[serde(skip)]
    pub side_channel_signaling_table_rank: Option<usize>,
    #[serde(skip)]
    pub signaling_relay_table_ranks: BTreeMap<String, usize>,
    #[serde(default)]
    pub disabled_tcp_addresses: BTreeSet<std::net::SocketAddr>,
    #[serde(default)]
    pub path_selection: crate::path_selection::PathSelectionPolicy,
    /// Ordered external + preferred-member `DataRelay` priority rankings.
    #[serde(skip)]
    pub relay_priority: crate::path_selection::RelayPriorityPolicy,
    /// Ordered `Signaling` priority group index per canonical relay origin.
    /// Lower group indices take precedence for Home Relay selection; relays
    /// expanded from the same rule (e.g. official 4-region pool) share a group.
    #[serde(skip)]
    pub signaling_relay_groups: BTreeMap<String, usize>,
    /// Overrides the endpoint's QUIC congestion control at startup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub congestion_control: Option<iroh::endpoint::CongestionControl>,
    #[serde(default)]
    pub maintenance: crate::network_maintenance::MaintenancePolicy,
    #[serde(default)]
    pub business_channel: crate::forwarding::ChannelPolicy,
    /// Explicitly trusted configuration publisher, distinct from membership.
    #[serde(default)]
    pub trusted_update_key: Option<VerifyingKey>,
}

const UPDATE_DOMAIN: &[u8] = b"miocube/resource-table/1\0";

pub(crate) type SideChannelDialFuture = std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = std::io::Result<(Vec<std::net::SocketAddr>, Option<RelayUrl>)>,
            > + Send,
    >,
>;

pub(crate) type SideChannelDialer =
    std::sync::Arc<dyn Fn(iroh::EndpointId, Duration) -> SideChannelDialFuture + Send + Sync>;

#[doc(hidden)]
#[derive(Clone, Default)]
pub struct LiveResourceOverride {
    snapshot: std::sync::Arc<std::sync::RwLock<Option<LiveResourceSnapshot>>>,
    relay_priority: std::sync::Arc<std::sync::RwLock<crate::path_selection::RelayPriorityPolicy>>,
    side_channel_dialer: std::sync::Arc<std::sync::RwLock<Option<SideChannelDialer>>>,
}

impl LiveResourceOverride {
    fn read_snapshot(&self) -> std::sync::RwLockReadGuard<'_, Option<LiveResourceSnapshot>> {
        self.snapshot.read().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn is_active(&self) -> bool {
        self.read_snapshot().is_some()
    }

    pub(crate) fn relay_priority_handle(
        &self,
    ) -> std::sync::Arc<std::sync::RwLock<crate::path_selection::RelayPriorityPolicy>> {
        self.relay_priority.clone()
    }

    pub(crate) fn set_side_channel_dialer(&self, dialer: Option<SideChannelDialer>) {
        *self
            .side_channel_dialer
            .write()
            .unwrap_or_else(|e| e.into_inner()) = dialer;
    }

    pub(crate) fn side_channel_dialer(&self) -> Option<SideChannelDialer> {
        self.side_channel_dialer
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

pub(crate) struct LiveResourceSnapshot {
    allowed: Vec<(ResourceOrigin, BTreeSet<ResourceUse>)>,
    config: Box<ResourceConfig>,
}

impl std::fmt::Debug for LiveResourceOverride {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LiveResourceOverride(..)")
    }
}

impl PartialEq for LiveResourceOverride {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for LiveResourceOverride {}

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
                    uses: BTreeSet::from([
                        ResourceUse::Observation,
                        ResourceUse::DataRelay,
                        ResourceUse::Signaling,
                    ]),
                    limitation: "number0 public relay: best effort, no availability guarantee; QAD and end-to-end encrypted relay, not membership authority".into(),
                })
                .chain([
                    Resource {
                        url: "stun://stun.cloudflare.com:3478/".into(),
                        uses: BTreeSet::from([ResourceUse::Observation]),
                        limitation: "Cloudflare documented public STUN/UDP Binding; best effort observation only, no TURN allocation or data relay".into(),
                    },
                    Resource {
                        url: "stun://stun.miwifi.com:3478/".into(),
                        uses: BTreeSet::from([ResourceUse::Observation]),
                        limitation: "Xiaomi public STUN/UDP Binding; best effort observation only, no TURN allocation or data relay".into(),
                    },
                    Resource {
                        url: "stun://stun.chat.bilibili.com:3478/".into(),
                        uses: BTreeSet::from([ResourceUse::Observation]),
                        limitation: "Bilibili public STUN/UDP Binding; best effort observation only, no TURN allocation or data relay".into(),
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
        config.port_mapping = PortMapping::all();
        config
    }
}

impl ResourceConfig {
    /// Permitted RFC 8489 UDP observers, separate from HTTPS QAD facilities.
    pub fn udp_stun_resources(&self) -> Vec<iroh::RelayUrl> {
        self.stun_resources("stun")
    }

    /// Permitted STUN-over-TCP service names, resolved at the actual endpoint.
    pub fn tcp_stun_resources(&self) -> Vec<iroh::RelayUrl> {
        self.stun_resources("stun+tcp")
    }

    /// Permitted encrypted HTTPS observers projected from network policy.
    /// Kept separate from `relay_map(ResourceUse::Observation)` so port-7842
    /// QAD probes are never sent to port-443 HTTPS endpoints.
    pub fn https_observer_resources(&self) -> Vec<iroh::RelayUrl> {
        if let Some(snapshot) = self.live_override.read_snapshot().as_ref() {
            return snapshot.config.https_observer_resources_direct();
        }
        self.https_observer_resources_direct()
    }

    fn https_observer_resources_direct(&self) -> Vec<iroh::RelayUrl> {
        if self.disabled_uses.contains(&ResourceUse::Observation) {
            return Vec::new();
        }
        let mut seen = BTreeSet::new();
        let mut urls = Vec::new();
        for raw in &self.https_observers {
            let trimmed = raw.trim();
            let Ok(url) = trimmed.parse::<iroh::RelayUrl>() else {
                continue;
            };
            if !crate::tcp_observation::is_https_observer_url(&url) {
                continue;
            }
            let Some(origin) = ResourceOrigin::native(url.as_str()) else {
                continue;
            };
            if self.permits_use(&origin, ResourceUse::Observation)
                && seen.insert(origin.to_string())
            {
                urls.push(url);
            }
        }
        urls
    }

    /// Permitted TCP observation facilities in encrypted-first order:
    /// `https_observer_resources()` followed by plaintext `tcp_stun_resources()`.
    pub fn tcp_observation_resources(&self) -> Vec<iroh::RelayUrl> {
        let mut urls = self.https_observer_resources();
        let mut seen: BTreeSet<String> = urls
            .iter()
            .filter_map(|url| resource_origin(url.as_str()))
            .collect();
        for stun in self.tcp_stun_resources() {
            if let Some(origin) = resource_origin(stun.as_str())
                && seen.insert(origin)
            {
                urls.push(stun);
            }
        }
        urls
    }

    pub(crate) fn has_live_override(&self) -> bool {
        self.live_override.is_active()
    }

    fn stun_resources(&self, scheme: &str) -> Vec<iroh::RelayUrl> {
        if let Some(snapshot) = self.live_override.read_snapshot().as_ref() {
            return snapshot.config.stun_resources_direct(scheme);
        }
        self.stun_resources_direct(scheme)
    }

    fn stun_resources_direct(&self, scheme: &str) -> Vec<iroh::RelayUrl> {
        let mut seen = BTreeSet::new();
        let mut urls = Vec::new();
        for resource in self.configured_resources() {
            let Ok(url) = resource.url.parse::<iroh::RelayUrl>() else {
                continue;
            };
            if url.scheme() == scheme
                && self.allows_direct(&resource.url, ResourceUse::Observation)
                && let Some(origin) = resource_origin(&resource.url)
                && seen.insert(origin)
            {
                urls.push(url);
            }
        }
        urls
    }

    #[cfg(feature = "rtc-probe")]
    pub fn rtc_ice_profile(&self) -> miocube_core::rtc_ice_profile::RtcIceProfile {
        let rules: Vec<miocube_types::network_policy::ObservationRule> = self
            .udp_stun_resources()
            .into_iter()
            .map(|url| miocube_types::network_policy::ObservationRule {
                kind: miocube_types::network_policy::ObservationTransportKind::Stun,
                url: url.to_string(),
                enabled: true,
            })
            .collect();
        miocube_core::rtc_ice_profile::RtcIceProfile::from_observation_rules(&rules, &[])
    }
    pub fn with_defaults(defaults: ResourceTable) -> Self {
        Self {
            defaults,
            replacement: None,
            disabled: BTreeSet::new(),
            disabled_uses: BTreeSet::new(),
            lan_discovery: LanDiscovery::Disabled,
            port_mapping: PortMapping::disabled(),
            udp_listen_port: None,
            tcp_listen: None,
            relay_auth_tokens: BTreeMap::new(),
            bootstrap_signaling: Vec::new(),
            live_override: LiveResourceOverride::default(),
            observation_addresses: BTreeMap::new(),
            observation_quic_ports: BTreeMap::new(),
            https_observers: Vec::new(),
            udp_direct_disabled: false,
            tcp_direct_disabled: false,
            direct_ip_family: DirectIpFamily::Dual,
            direct_public_only: false,
            member_data_relay_disabled: false,
            member_signaling_disabled: false,
            side_channel_signaling_rank: None,
            member_signaling_table_rank: None,
            iroh_signaling_table_rank: None,
            side_channel_signaling_table_rank: None,
            signaling_relay_table_ranks: BTreeMap::new(),
            disabled_tcp_addresses: BTreeSet::new(),
            path_selection: Default::default(),
            relay_priority: Default::default(),
            signaling_relay_groups: BTreeMap::new(),
            congestion_control: None,
            maintenance: Default::default(),
            business_channel: Default::default(),
            trusted_update_key: None,
        }
    }

    pub fn allows(&self, url: &str, usage: ResourceUse) -> bool {
        if let Some(snapshot) = self.live_override.read_snapshot().as_ref() {
            return snapshot.config.allows_direct(url, usage);
        }
        self.allows_direct(url, usage)
    }

    pub fn allows_relay_transport(&self, url: &str) -> bool {
        self.allows(url, ResourceUse::DataRelay) || self.allows(url, ResourceUse::Signaling)
    }

    pub fn relay_priority_rank(&self, url: &RelayUrl) -> u16 {
        if let Some(snapshot) = self.live_override.read_snapshot().as_ref() {
            return snapshot
                .config
                .relay_priority
                .external_relay_rank(url)
                .unwrap_or(u16::MAX);
        }
        self.relay_priority
            .external_relay_rank(url)
            .unwrap_or(u16::MAX)
    }

    pub fn data_relay_route_rank(&self, address: &iroh::TransportAddr) -> u16 {
        if let Some(snapshot) = self.live_override.read_snapshot().as_ref() {
            return snapshot
                .config
                .relay_priority
                .relay_rank(address)
                .unwrap_or(u16::MAX);
        }
        self.relay_priority.relay_rank(address).unwrap_or(u16::MAX)
    }

    pub(crate) fn signaling_route_table_rank(&self, address: &iroh::TransportAddr) -> usize {
        if let Some(snapshot) = self.live_override.read_snapshot().as_ref() {
            return snapshot.config.signaling_route_table_rank_direct(address);
        }
        self.signaling_route_table_rank_direct(address)
    }

    fn signaling_route_table_rank_direct(&self, address: &iroh::TransportAddr) -> usize {
        match address {
            iroh::TransportAddr::Relay(url) => resource_origin(url.as_str())
                .and_then(|origin| self.signaling_relay_table_ranks.get(&origin).copied())
                .or_else(|| self.signaling_relay_group(url.as_str()))
                .unwrap_or(usize::MAX),
            iroh::TransportAddr::Custom(_) => self.member_signaling_table_rank.unwrap_or(usize::MAX),
            _ => usize::MAX,
        }
    }

    pub(crate) fn restricted_signaling_is_rank_zero(&self) -> bool {
        if let Some(snapshot) = self.live_override.read_snapshot().as_ref() {
            return snapshot.config.restricted_signaling_is_rank_zero_direct();
        }
        self.restricted_signaling_is_rank_zero_direct()
    }

    fn restricted_signaling_is_rank_zero_direct(&self) -> bool {
        self.member_signaling_table_rank == Some(0)
            || (self.iroh_signaling_table_rank == Some(0)
                && self.relay_priority.external_relay_ranks.is_empty())
    }

    /// Order `DataRelay` and `Signaling` fallback URLs primarily by user
    /// `policy.data_relays` rank (0-based), using peer-hint / connected state
    /// and `signaling_relay_group` only as tie-breakers among relays sharing the
    /// same `relay_priority_rank`. Unranked signaling-only relays follow
    /// `policy.signaling` table order before connected-state tie-breaking.
    pub(crate) fn sort_relay_fallbacks(
        &self,
        fallbacks: &mut [RelayUrl],
        connected_relays: &[RelayUrl],
        peer_hint_relays: &BTreeSet<RelayUrl>,
    ) {
        fallbacks.sort_by_key(|url| {
            let data_rank = self.relay_priority_rank(url);
            let not_peer_hint = !peer_hint_relays.contains(url);
            let not_connected = !connected_relays.iter().any(|connected| connected == url);
            let signaling_group = self
                .signaling_relay_group(url.as_str())
                .unwrap_or(usize::MAX);
            if data_rank < u16::MAX {
                (
                    data_rank,
                    0usize,
                    not_peer_hint,
                    not_connected,
                    signaling_group,
                )
            } else {
                (
                    data_rank,
                    signaling_group,
                    not_peer_hint,
                    not_connected,
                    signaling_group,
                )
            }
        });
    }

    fn allows_direct(&self, url: &str, usage: ResourceUse) -> bool {
        let Some(origin) = ResourceOrigin::native(url) else {
            return false;
        };
        if !self.permits_use(&origin, usage) {
            return false;
        }
        if self.configured_resources().iter().any(|resource| {
            ResourceOrigin::native(&resource.url)
                .is_some_and(|grant| grant.grants(&resource.uses, &origin, usage))
        }) {
            return true;
        }
        if usage == ResourceUse::Observation
            && !self.disabled_uses.contains(&ResourceUse::Observation)
        {
            let origin_key = origin.to_string();
            return self.https_observers.iter().any(|raw| {
                raw.trim()
                    .parse::<iroh::RelayUrl>()
                    .ok()
                    .filter(crate::tcp_observation::is_https_observer_url)
                    .and_then(|parsed| ResourceOrigin::native(parsed.as_str()))
                    .is_some_and(|configured| configured.to_string() == origin_key)
            });
        }
        false
    }

    fn configured_resources(&self) -> &[Resource] {
        self.replacement
            .as_ref()
            .unwrap_or(&self.defaults.resources)
    }

    fn permits_use(&self, origin: &ResourceOrigin, usage: ResourceUse) -> bool {
        !self.disabled_uses.contains(&usage)
            && !self.disabled.iter().any(|(url, purpose)| {
                ResourceOrigin::native(url).is_some_and(|deny| deny.denies(*purpose, origin, usage))
            })
    }

    /// Freeze the same startup consent as `allows`, without reparsing the
    /// configured origins while QUIC holds its connection lock on every send.
    pub(crate) fn prepare_resource_permission(
        &self,
    ) -> impl Fn(&RelayUrl, ResourceUse) -> bool + Send + Sync + use<> {
        let allowed = self.preparse_allowed_origins();
        let live = self.live_override.clone();
        move |url, usage| {
            if let Some(snapshot) = live.read_snapshot().as_ref() {
                return snapshot
                    .allowed
                    .iter()
                    .any(|(grant, uses)| grant.grants_relay(uses, url, usage));
            }
            allowed
                .iter()
                .any(|(grant, uses)| grant.grants_relay(uses, url, usage))
        }
    }

    fn preparse_allowed_origins(&self) -> Vec<(ResourceOrigin, BTreeSet<ResourceUse>)> {
        let mut allowed: Vec<(ResourceOrigin, BTreeSet<ResourceUse>)> = self
            .configured_resources()
            .iter()
            .filter_map(|resource| {
                let origin = ResourceOrigin::native(&resource.url)?;
                let uses: BTreeSet<_> = resource
                    .uses
                    .iter()
                    .copied()
                    .filter(|usage| self.permits_use(&origin, *usage))
                    .collect();
                (!uses.is_empty()).then_some((origin, uses))
            })
            .collect();
        for observer in &self.https_observers {
            if let Some(origin) = ResourceOrigin::native(observer)
                && self.permits_use(&origin, ResourceUse::Observation)
            {
                let mut uses = BTreeSet::new();
                uses.insert(ResourceUse::Observation);
                allowed.push((origin, uses));
            }
        }
        allowed
    }

    pub(crate) fn install_live_override(&self, mut next: ResourceConfig) {
        next.live_override = LiveResourceOverride::default();
        *self
            .live_override
            .relay_priority
            .write()
            .unwrap_or_else(|e| e.into_inner()) = next.relay_priority.clone();
        let allowed = next.preparse_allowed_origins();
        *self
            .live_override
            .snapshot
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(LiveResourceSnapshot {
            allowed,
            config: Box::new(next),
        });
    }

    pub(crate) fn signaling_relay_group(&self, url: &str) -> Option<usize> {
        let origin = resource_origin(url)?;
        if let Some(snapshot) = self.live_override.read_snapshot().as_ref() {
            return snapshot.config.signaling_relay_groups.get(&origin).copied();
        }
        self.signaling_relay_groups.get(&origin).copied()
    }

    pub(crate) fn is_member_signaling_disabled(&self) -> bool {
        if let Some(snapshot) = self.live_override.read_snapshot().as_ref() {
            return snapshot.config.member_signaling_disabled;
        }
        self.member_signaling_disabled
    }

    pub(crate) fn side_channel_signaling_precedes_iroh(&self) -> bool {
        if let Some(snapshot) = self.live_override.read_snapshot().as_ref() {
            return snapshot
                .config
                .side_channel_signaling_rank
                .is_some_and(|sc_rank| {
                    snapshot
                        .config
                        .signaling_relay_groups
                        .values()
                        .min()
                        .is_none_or(|&iroh_min| sc_rank < iroh_min)
                });
        }
        self.side_channel_signaling_rank.is_some_and(|sc_rank| {
            self.signaling_relay_groups
                .values()
                .min()
                .is_none_or(|&iroh_min| sc_rank < iroh_min)
        })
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

    pub fn set_relay_auth_token(&mut self, url: &str, token: Option<String>) {
        let Some(origin) = resource_origin(url) else {
            return;
        };
        match token.filter(|t| !t.is_empty()) {
            Some(secret) => {
                self.relay_auth_tokens
                    .insert(origin, zeroize::Zeroizing::new(secret));
            }
            None => {
                self.relay_auth_tokens.remove(&origin);
            }
        }
    }

    pub fn relay_auth_token(&self, url: &str) -> Option<String> {
        if let Some(snapshot) = self.live_override.read_snapshot().as_ref() {
            return snapshot.config.relay_auth_token_direct(url);
        }
        self.relay_auth_token_direct(url)
    }

    fn relay_auth_token_direct(&self, url: &str) -> Option<String> {
        let origin = resource_origin(url)?;
        self.relay_auth_tokens
            .get(&origin)
            .map(|secret| secret.as_str().to_owned())
    }

    /// Relays enabled for either `DataRelay` or `Signaling` residency/transport, with `auth_token` attached.
    pub fn relay_map_for_transport(&self) -> Result<RelayMap, std::io::Error> {
        if let Some(snapshot) = self.live_override.read_snapshot().as_ref() {
            return snapshot.config.relay_map_for_transport_direct();
        }
        self.relay_map_for_transport_direct()
    }

    fn relay_map_for_transport_direct(&self) -> Result<RelayMap, std::io::Error> {
        self.configured_resources()
            .iter()
            .filter(|resource| {
                self.allows_direct(&resource.url, ResourceUse::DataRelay)
                    || self.allows_direct(&resource.url, ResourceUse::Signaling)
            })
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
                        relay.auth_token = self.relay_auth_token_direct(relay.url.as_str());
                        relay
                    })
                    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(RelayMap::from_iter)
    }

    pub fn bootstrap_contact(
        &self,
    ) -> Result<crate::client_invitation::BootstrapContact, std::io::Error> {
        if let Some(snapshot) = self.live_override.read_snapshot().as_ref() {
            return snapshot.config.bootstrap_contact_direct();
        }
        self.bootstrap_contact_direct()
    }

    fn bootstrap_contact_direct(
        &self,
    ) -> Result<crate::client_invitation::BootstrapContact, std::io::Error> {
        let mut relays = Vec::new();
        let mut seen = BTreeSet::new();
        for resource in self.configured_resources() {
            let allows_data = self.allows_direct(&resource.url, ResourceUse::DataRelay);
            let allows_sig = self.allows_direct(&resource.url, ResourceUse::Signaling);
            if !(allows_data || allows_sig) {
                continue;
            }
            let Ok(parsed) = resource.url.parse::<RelayUrl>() else {
                continue;
            };
            if !matches!(parsed.scheme(), "http" | "https") {
                continue;
            }
            let canonical = parsed.to_string();
            if !seen.insert(canonical.clone()) {
                continue;
            }
            let mut entry =
                crate::client_invitation::BootstrapRelay::new(canonical.clone())
                    .with_data_relay(allows_data);
            if let Some(token) = self.relay_auth_token_direct(&canonical) {
                entry = entry.with_auth_token(token);
            }
            relays.push(entry);
        }
        Ok(crate::client_invitation::BootstrapContact {
            relays,
            signaling: self.bootstrap_signaling.clone(),
        })
    }

    pub fn relay_map(&self, usage: ResourceUse) -> Result<RelayMap, std::io::Error> {
        if let Some(snapshot) = self.live_override.read_snapshot().as_ref() {
            return snapshot.config.relay_map_direct(usage);
        }
        self.relay_map_direct(usage)
    }

    fn relay_map_direct(&self, usage: ResourceUse) -> Result<RelayMap, std::io::Error> {
        self.configured_resources()
            .iter()
            .filter(|resource| self.allows_direct(&resource.url, usage))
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
                        relay.auth_token = self.relay_auth_token_direct(relay.url.as_str());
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
        *self
            .live_override
            .relay_priority
            .write()
            .unwrap_or_else(|e| e.into_inner()) = self.relay_priority.clone();
        let carriers = crate::path_selection::CarrierClasses::native(rtc_installed)
            .with_relay_priority(self.relay_priority.clone())
            .with_live_relay_priority(self.live_override.relay_priority_handle());
        let builder = builder
            .default_connection_path_selector(self.path_selection.selector_with_carriers(carriers)?);
        let builder = match self.congestion_control {
            Some(control) => builder.congestion_control(control),
            None => builder,
        };
        let udp_port = self.udp_listen_port.map_or(0, NonZeroU16::get);
        let builder = if self.udp_direct_disabled {
            builder.clear_ip_transports()
        } else {
            match (self.direct_ip_family, udp_port) {
                (DirectIpFamily::Dual, 0) => builder,
                (DirectIpFamily::Dual, port) => {
                    let b = builder
                        .clear_ip_transports()
                        .bind_addr(std::net::SocketAddr::V4(std::net::SocketAddrV4::new(
                            std::net::Ipv4Addr::UNSPECIFIED,
                            port,
                        )))
                        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
                    b.bind_addr(std::net::SocketAddr::V6(std::net::SocketAddrV6::new(
                        std::net::Ipv6Addr::UNSPECIFIED,
                        port,
                        0,
                        0,
                    )))
                    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?
                }
                (DirectIpFamily::Ipv4Only, port) => builder
                    .clear_ip_transports()
                    .bind_addr(std::net::SocketAddr::V4(std::net::SocketAddrV4::new(
                        std::net::Ipv4Addr::UNSPECIFIED,
                        port,
                    )))
                    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?,
                (DirectIpFamily::Ipv6Only, port) => builder
                    .clear_ip_transports()
                    .bind_addr(std::net::SocketAddr::V6(std::net::SocketAddrV6::new(
                        std::net::Ipv6Addr::UNSPECIFIED,
                        port,
                        0,
                        0,
                    )))
                    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?,
            }
        };
        let tcp = (!self.tcp_direct_disabled).then(|| {
            let traffic = std::sync::Arc::new(crate::tcp_transport::Traffic::default());
            let mut transport = match (self.tcp_listen, self.direct_ip_family) {
                (Some(address), _) => crate::tcp_transport::TcpTransport::listen(address, traffic),
                (None, DirectIpFamily::Dual) => {
                    crate::tcp_transport::TcpTransport::dual_stack(traffic)
                }
                (None, DirectIpFamily::Ipv4Only) => crate::tcp_transport::TcpTransport::listen(
                    std::net::SocketAddr::V4(std::net::SocketAddrV4::new(
                        std::net::Ipv4Addr::UNSPECIFIED,
                        0,
                    )),
                    traffic,
                ),
                (None, DirectIpFamily::Ipv6Only) => crate::tcp_transport::TcpTransport::listen(
                    std::net::SocketAddr::V6(std::net::SocketAddrV6::new(
                        std::net::Ipv6Addr::UNSPECIFIED,
                        0,
                        0,
                        0,
                    )),
                    traffic,
                ),
            };
            transport = transport.with_port_mapping(self.port_mapping);
            if !self.tcp_observation_resources().is_empty() {
                transport = transport.with_punching();
            }
            transport
        });
        let builder = if let Some(transport) = &tcp {
            builder.add_custom_transport(std::sync::Arc::new(transport.clone()))
        } else {
            builder
        };
        let builder = builder.portmapper_config(self.port_mapping.to_iroh());
        let observation_config = self.clone();
        let custom_config = self.clone();
        let signaling_config = self.clone();
        let stun_config = self.clone();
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
                    if addr.id() == crate::member_transport::DATA_TRANSPORT_ID {
                        if !custom_config.allows_member_data_relay() {
                            return false;
                        }
                        if let Some(relay) = &member_relay {
                            return relay.permits_address(addr);
                        }
                    }
                    custom_config.allows_custom(addr)
                })
                .with_observation_addresses(move |url| {
                    observation_config.observation_dial_addresses(url)
                })
                .with_signaling_priority(move |url| {
                    signaling_config.signaling_relay_group(url.as_str())
                })
                .with_udp_stun_observers(move || stun_config.udp_stun_resources()),
            ),
            tcp,
        ))
    }

    /// Recognized TCP candidates are checked at actual fork send; unknown
    /// custom carriers retain their own auxiliary/use qualification.
    pub fn allows_direct_socket_addr(&self, addr: &std::net::SocketAddr) -> bool {
        self.direct_ip_family.allows_socket_addr(addr)
            && (!self.direct_public_only
                || iroh::address_scope::classify_ip_scope(addr.ip())
                    == Some(iroh::address_scope::AddressScope::Public))
    }

    pub fn allows_custom(&self, address: &iroh_base::CustomAddr) -> bool {
        if address.id() == crate::member_transport::DATA_TRANSPORT_ID {
            return self.allows_member_data_relay();
        }
        if address.id() != crate::tcp_transport::DATA_TRANSPORT_ID {
            return true;
        }
        !self.tcp_direct_disabled
            && crate::tcp_transport::TcpTransport::socket_addr(address).is_ok_and(|addr| {
                self.allows_direct_socket_addr(&addr)
                    && !self.disabled_tcp_addresses.contains(&addr)
            })
    }

    fn allows_data_path(
        &self,
        path: &iroh::TransportAddr,
        relay: Option<&crate::shared_member_relay::MemberRelay>,
    ) -> bool {
        match path {
            iroh::TransportAddr::Ip(addr) => {
                !self.udp_direct_disabled && self.allows_direct_socket_addr(addr)
            }
            iroh::TransportAddr::Relay(url) => self.allows(url.as_str(), ResourceUse::DataRelay),
            iroh::TransportAddr::Custom(address) => {
                if address.id() == crate::member_transport::DATA_TRANSPORT_ID
                    && let Some(relay) = relay
                {
                    return self.allows_member_data_relay() && relay.permits_address(address);
                }
                matches!(
                    address.id(),
                    crate::tcp_transport::DATA_TRANSPORT_ID
                        | crate::member_transport::DATA_TRANSPORT_ID
                        | crate::rtc_transport::TRANSPORT_ID
                ) && self.allows_custom(address)
            }
            _ => false,
        }
    }

    pub(crate) fn allows_member_data_relay(&self) -> bool {
        if let Some(snapshot) = self.live_override.read_snapshot().as_ref() {
            return snapshot.config.allows_member_data_relay_direct();
        }
        self.allows_member_data_relay_direct()
    }

    fn allows_member_data_relay_direct(&self) -> bool {
        !self.member_data_relay_disabled && !self.disabled_uses.contains(&ResourceUse::DataRelay)
    }

    pub(crate) fn allows_member_contact_carrier(&self, address: &iroh_base::CustomAddr) -> bool {
        if let Some(snapshot) = self.live_override.read_snapshot().as_ref() {
            return !snapshot.config.member_signaling_disabled
                && !snapshot
                    .config
                    .disabled_uses
                    .contains(&ResourceUse::Signaling)
                && Self::is_restricted_contact_carrier(address.id());
        }
        !self.member_signaling_disabled
            && !self.disabled_uses.contains(&ResourceUse::Signaling)
            && Self::is_restricted_contact_carrier(address.id())
    }

    pub(crate) fn is_restricted_contact_carrier(id: u64) -> bool {
        id == crate::member_transport::TRANSPORT_ID
    }
}

/// Resource identity is the service origin, not an input URL's spelling or
/// fixed protocol path. A DNS absolute-name suffix also names the same service.
pub(crate) fn resource_origin(value: &str) -> Option<String> {
    ResourceOrigin::native(value).map(|origin| origin.to_string())
}

fn same_contact_origin(left: &str, right: &str) -> bool {
    ResourceOrigin::native(left).is_some_and(|left| {
        ResourceOrigin::native(right).is_some_and(|right| left.same_contact(&right))
    })
}

const CONTACT_BACKOFF_CAP_SECS: u64 = 300;
const CONTACT_BACKOFF_JITTER_PERCENT: u8 = 10;
const CONTACT_SWEEP_IDLE_WINDOW: Duration = Duration::from_secs(900);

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
    Recovery,
    Background,
    Rotation,
    Standby,
}

type ContactStates = std::sync::Arc<std::sync::Mutex<ContactBudget>>;

// Scheduled and on-demand background contacts share one reservation per
// identity. Network changes and successful contacts can reset the same clock.
struct ContactBudget {
    contacts: BTreeMap<(iroh::EndpointId, ContactClass), ContactBackoff>,
    next_sweep: Instant,
    changes: tokio::sync::watch::Sender<()>,
    wake_events: tokio::sync::watch::Sender<u64>,
    pending_sync_peers: BTreeSet<iroh::EndpointId>,
    sync_all_generation: u64,
    standby: Schedule<iroh::EndpointId>,
    started: tokio::time::Instant,
}

impl ContactBudget {
    fn new(limit: Option<usize>) -> Self {
        Self {
            contacts: BTreeMap::new(),
            next_sweep: Instant::now(),
            changes: tokio::sync::watch::channel(()).0,
            wake_events: tokio::sync::watch::channel(0).0,
            pending_sync_peers: BTreeSet::new(),
            sync_all_generation: 0,
            standby: Schedule::new(limit, MEMBER_BUILD_LIMIT, RetryPolicy::NATIVE),
            started: tokio::time::Instant::now(),
        }
    }

    fn sweep(&mut self, now: Instant) {
        if now >= self.next_sweep {
            self.next_sweep = now + Duration::from_secs(60);
            self.contacts.retain(|_, state| {
                state.in_flight
                    || state.retry_at.is_some_and(|at| {
                        now.saturating_duration_since(at) < CONTACT_SWEEP_IDLE_WINDOW
                    })
            });
        }
    }

    fn notify_wake(&mut self) {
        let next = self.wake_events.borrow().wrapping_add(1);
        self.wake_events.send_replace(next);
    }

    fn reset(&mut self, id: iroh::EndpointId, class: ContactClass) {
        let key = (id, class);
        if let Some(state) = self.contacts.get_mut(&key) {
            if state.in_flight {
                state.reset();
            } else {
                self.contacts.remove(&key);
            }
            self.changes.send_replace(());
        }
    }

    fn wake_peer_background(&mut self, id: iroh::EndpointId) {
        self.reset(id, ContactClass::Background);
        self.standby.reset_retry(id);
        self.pending_sync_peers.insert(id);
        self.changes.send_replace(());
        self.notify_wake();
    }

    fn wake_all_background(&mut self) {
        let bg_peers: Vec<_> = self
            .contacts
            .keys()
            .filter_map(|&(id, class)| (class == ContactClass::Background).then_some(id))
            .collect();
        for id in bg_peers {
            self.reset(id, ContactClass::Background);
        }
        self.standby.reset_all_retries();
        self.sync_all_generation = self.sync_all_generation.wrapping_add(1);
        self.changes.send_replace(());
        self.notify_wake();
    }

    fn succeeded(&mut self, id: iroh::EndpointId) {
        for class in [
            ContactClass::Foreground,
            ContactClass::Recovery,
            ContactClass::Background,
            ContactClass::Rotation,
        ] {
            self.reset(id, class);
        }
        self.standby.reset_retry(id);
    }
}

/// Reserve before spawning so a dropped, aborted or panicked task releases
/// its slot even if the future was never polled.
pub(crate) struct StandbyAttempt {
    states: ContactStates,
    dial: Dial<iroh::EndpointId>,
}

impl StandbyAttempt {
    pub(crate) fn peer(&self) -> iroh::EndpointId {
        self.dial.peer
    }

    fn finish(&self, connected: bool) {
        let mut budget = self.states.lock().unwrap_or_else(|e| e.into_inner());
        let now = budget.started.elapsed();
        if budget.standby.finished(self.dial, connected, now) && connected {
            budget.succeeded(self.peer());
        }
    }

    #[cfg(test)]
    pub(crate) fn finish_for_test(&self, connected: bool) {
        self.finish(connected);
    }
}

impl Drop for StandbyAttempt {
    fn drop(&mut self) {
        self.states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .standby
            .cancelled(self.dial);
    }
}

pub(crate) struct ContactAttempt {
    states: ContactStates,
    id: iroh::EndpointId,
    class: ContactClass,
    deadline: n0_future::time::Instant,
    resolved: std::sync::atomic::AtomicBool,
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
        let mut backoff = states.lock().unwrap_or_else(|e| e.into_inner());
        backoff.sweep(Instant::now());
        if class == ContactClass::Foreground {
            backoff.wake_peer_background(id);
        }
        let state = backoff.contacts.entry((id, class)).or_default();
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
            deadline,
            resolved: std::sync::atomic::AtomicBool::new(false),
        })
    }

    pub(crate) fn deadline(&self) -> n0_future::time::Instant {
        self.deadline
    }

    pub(crate) fn class(&self) -> ContactClass {
        self.class
    }

    pub(crate) fn succeeded(&self) {
        self.resolved
            .store(true, std::sync::atomic::Ordering::Release);
        self.states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .succeeded(self.id);
    }

    pub(crate) fn failed(&self, cause: String) -> ResourceContactError {
        self.resolved
            .store(true, std::sync::atomic::Ordering::Release);
        self.states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contacts
            .entry((self.id, self.class))
            .or_default()
            .failed(cause)
    }

    fn release_without_backoff(&self) {
        self.resolved
            .store(true, std::sync::atomic::Ordering::Release);
    }
}
impl Drop for ContactAttempt {
    fn drop(&mut self) {
        let mut budget = self.states.lock().unwrap_or_else(|e| e.into_inner());
        let key = (self.id, self.class);
        if let Some(state) = budget.contacts.get_mut(&key) {
            state.in_flight = false;
            if !self.resolved.load(std::sync::atomic::Ordering::Acquire) {
                // Dropping an unfinished background ContactAttempt for an already-failing
                // offline peer (e.g. caller task cancelled via tokio::select!) must NOT
                // reset its existing offline backoff to immediate retry. Foreground/Recovery
                // callers and fresh peers (failures == 0) remain eligible for immediate
                // caller-budgeted retries.
                let now = Instant::now();
                if self.class == ContactClass::Background
                    && state.failures > 0
                    && state.retry_at.is_none_or(|at| at <= now)
                {
                    let _ = state.failed("contact attempt cancelled before completion".into());
                } else if state.failures == 0 && state.retry_at.is_none() {
                    budget.contacts.remove(&key);
                }
            } else if state.failures == 0 && state.retry_at.is_none() {
                budget.contacts.remove(&key);
            }
            budget.changes.send_replace(());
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
        let base_secs = (1u64 << self.failures.min(9)).min(CONTACT_BACKOFF_CAP_SECS);
        self.failures = self.failures.saturating_add(1);
        let retry_after = miocube_core::maintenance_policy::jittered_delay(
            Duration::from_secs(base_secs),
            CONTACT_BACKOFF_JITTER_PERCENT,
        );
        self.retry_at = Some(Instant::now() + retry_after);
        self.cause = Some(cause);
        ResourceContactError::TemporarilyUnreachable {
            retry_after,
            cause: self.cause.clone(),
        }
    }
}

enum ContactDeliveryError {
    PathBudget(crate::connection_coordinator::ConnectError),
    AdmissionDeadline(crate::connection_coordinator::ConnectError),
    Failed(String),
    Configuration(std::io::Error),
}

fn remember_has_new_addrs(
    existing: Option<&iroh::EndpointAddr>,
    incoming: &iroh::EndpointAddr,
) -> (bool, bool) {
    let mut has_new_any = false;
    let mut has_new_direct = false;
    for addr in &incoming.addrs {
        let already_known = existing.is_some_and(|prev| prev.addrs.contains(addr));
        if !already_known {
            has_new_any = true;
            if !matches!(addr, iroh::TransportAddr::Relay(_)) {
                has_new_direct = true;
            }
        }
    }
    (has_new_any, has_new_direct)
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
    fn enqueue_with<F, Fut>(self: &std::sync::Arc<Self>, peer: iroh::EndpointId, item: T, run: F)
    where
        F: Fn(T) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let start_worker = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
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
                        let mut state = queue.state.lock().unwrap_or_else(|e| e.into_inner());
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
    config: std::sync::Arc<ResourceConfig>,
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
    tcp: Option<crate::tcp_transport::TcpTransport>,
    native: Option<crate::native_path_adapter::NativePathAdapter>,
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
    pub fn config(&self) -> &ResourceConfig {
        &self.config
    }

    /// Hot-apply an updated [`ResourceConfig`] onto the live endpoint: updates
    /// pre-parsed [`RelayResourcePolicy`] permissions, reconciles the active
    /// `RelayMap` (including `auth_token` hot-reload via `insert_relay` and
    /// pruning disabled relays via `remove_relay`), and refreshes preferred
    /// member relay ordering.
    pub(crate) async fn apply_live_resource_config(
        &self,
        next: &ResourceConfig,
        preferred_peers: Vec<iroh::EndpointId>,
        member_relay_forwarding_enabled: bool,
    ) -> std::io::Result<()> {
        let next_map = next.relay_map_for_transport()?;
        let previous_urls: BTreeSet<RelayUrl> = {
            let guard = self.config.live_override.read_snapshot();
            let active_cfg = guard
                .as_ref()
                .map(|snap| snap.config.as_ref())
                .unwrap_or(self.config.as_ref());
            active_cfg
                .relay_map_for_transport_direct()
                .map(|map| map.urls::<Vec<_>>().into_iter().collect())
                .unwrap_or_default()
        };
        self.config.install_live_override(next.clone());

        let next_urls: BTreeSet<RelayUrl> = next_map.urls::<Vec<_>>().into_iter().collect();
        for url in &next_urls {
            if let Some(cfg) = next_map.get(url) {
                self.endpoint.insert_relay(url.clone(), cfg).await;
            }
        }
        for stale_url in previous_urls.difference(&next_urls) {
            let _ = self.endpoint.remove_relay(stale_url).await;
        }
        if let Some(provider) = &self.member_relay {
            // ADR-0023 / ADR-0040: `pause_member_relay_on_metered` only declines
            // acting as an opportunistic third-party MID1 forwarder (`forwarder`);
            // it MUST NEVER disable consuming member-relay as a client over a P0
            // Direct outer link (`transport`).
            let consumer_enabled = next.allows_member_data_relay() && provider.resource_allowed();
            let forwarder_enabled = consumer_enabled && member_relay_forwarding_enabled;
            provider
                .transport
                .with_consumer_preserved(consumer_enabled, || {
                    provider.set_enabled(forwarder_enabled);
                });
            if consumer_enabled && !forwarder_enabled {
                provider.transport.set_enabled(true);
            }
            provider.transport.set_preferred_peers(preferred_peers);
        }
        #[cfg(feature = "rtc-probe")]
        if let Some(rtc) = &self.rtc {
            let _ = rtc.set_ice_profile(next.rtc_ice_profile());
        }
        Ok(())
    }

    pub(crate) fn invitation_contact(
        &self,
    ) -> std::io::Result<(
        iroh::EndpointAddr,
        crate::client_invitation::BootstrapContact,
    )> {
        let bootstrap = self.config.bootstrap_contact()?;
        let mut address = self.endpoint.addr();
        #[cfg(test)]
        if let Ok(extra) = crate::native_pairing::test_delivery::EXTRA_HINT.try_with(|addr| *addr) {
            address.addrs.insert(iroh::TransportAddr::Ip(extra));
        }
        address.addrs.retain(|route| match route {
            iroh::TransportAddr::Ip(addr) => {
                !self.config.udp_direct_disabled && self.config.allows_direct_socket_addr(addr)
            }
            iroh::TransportAddr::Relay(url) => {
                self.config.allows(url.as_str(), ResourceUse::DataRelay)
                    || self.config.allows(url.as_str(), ResourceUse::Signaling)
            }
            _ => false,
        });
        address.addrs.extend(
            self.endpoint
                .custom_addrs()
                .into_iter()
                .filter(|addr| {
                    addr.id() == crate::tcp_transport::DATA_TRANSPORT_ID
                        && self.config.allows_custom(addr)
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
        let budget = ContactBudget::new(config.maintenance.standby_member_limit);
        Self {
            endpoint,
            config: config.into(),
            timeout: crate::connection_budget::DEFAULT,
            backoff: std::sync::Arc::new(std::sync::Mutex::new(budget)),
            contacts: iroh::address_lookup::memory::MemoryLookup::new(),
            member_contacts: None,
            contact_observations: std::sync::Arc::new(ContactObservationQueue::default()),
            member_session_installer: std::sync::Mutex::new(None),
            member_fusion: None,
            member_relay: None,
            tcp: None,
            native: None,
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
        self.coordinator_for(self.endpoint.clone())
    }

    fn coordinator_for(
        &self,
        endpoint: iroh::endpoint::RestrictedEndpoint,
    ) -> crate::connection_coordinator::ConnectionCoordinator {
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
        if self.config.allows_member_data_relay()
            && self
                .endpoint
                .custom_addrs()
                .iter()
                .any(|address| address.id() == crate::member_transport::DATA_TRANSPORT_ID)
        {
            permitted |= RELAY;
            contact_ids.push(crate::member_transport::DATA_TRANSPORT_ID);
        }
        if self
            .endpoint
            .custom_addrs()
            .iter()
            .any(|address| self.config.allows_member_contact_carrier(address))
        {
            contact_ids.push(crate::member_transport::TRANSPORT_ID);
        }
        crate::connection_coordinator::ConnectionCoordinator::new_restricted(
            endpoint,
            permitted,
            contact_ids,
        )
        .with_member_contact(crate::member_transport::TRANSPORT_ID)
        .with_member_data(crate::member_transport::DATA_TRANSPORT_ID)
        .with_member_contacts(self.member_contacts.clone().map(|contacts| {
            contacts as std::sync::Arc<dyn crate::connection_coordinator::MemberContactBook>
        }))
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
        .with_resources((*self.config).clone())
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

    /// Apply updated router port-mapping switches immediately to both live UDP
    /// and TCP transports without recreating the endpoint.
    pub(crate) fn set_port_mapping(&self, mapping: PortMapping) {
        if !self.config.udp_direct_disabled {
            self.endpoint.set_portmapper_config(mapping.to_iroh());
        }
        if let Some(tcp) = &self.tcp {
            tcp.set_port_mapping(mapping);
        }
    }

    /// Apply updated router port-mapping switches and wait for both live UDP
    /// and TCP portmapper tasks to process the configuration change.
    pub(crate) async fn set_port_mapping_and_wait(&self, mapping: PortMapping) {
        let udp = async {
            if !self.config.udp_direct_disabled {
                self.endpoint
                    .set_portmapper_config_and_wait(mapping.to_iroh())
                    .await;
            }
        };
        let tcp = async {
            if let Some(tcp) = &self.tcp {
                tcp.set_port_mapping_and_wait(mapping).await;
            }
        };
        tokio::join!(udp, tcp);
    }

    /// Read the current live UDP and TCP port-mapping lease state paired with
    /// the saved protocol switches.
    pub(crate) fn port_mapping_status(&self, config: PortMapping) -> PortMappingRuntimeStatus {
        let udp = PortMappingTransportStatus::from(self.endpoint.portmapper_status());
        let tcp = self
            .tcp
            .as_ref()
            .map(crate::tcp_transport::TcpTransport::port_mapping_status)
            .map(PortMappingTransportStatus::from)
            .unwrap_or_default();
        PortMappingRuntimeStatus { config, udp, tcp }
    }

    /// Candidate eligibility for an existing member data connection. Unknown
    /// custom/signaling carriers are never promoted by the repair coordinator.
    pub(crate) fn allows_data_path(&self, path: &iroh::TransportAddr) -> bool {
        self.config
            .allows_data_path(path, self.member_relay.as_ref().map(|r| &r.transport))
    }

    /// Observers may outlive their client. Retain its policy and live relay
    /// registrations without keeping the endpoint itself open.
    pub(crate) fn member_path_classifier(
        &self,
    ) -> impl Fn(&iroh::TransportAddr) -> Option<crate::path_selection::MemberPathKind> + use<>
    {
        #[cfg(feature = "rtc-probe")]
        let rtc = self.rtc.is_some();
        #[cfg(not(feature = "rtc-probe"))]
        let rtc = false;
        let carriers = crate::path_selection::CarrierClasses::native(rtc);
        let config = self.config.clone();
        let relay = self.member_relay.as_ref().map(|r| r.transport.clone());
        move |path| {
            let allowed = match path {
                iroh::TransportAddr::Custom(address)
                    if address.id() != crate::member_transport::DATA_TRANSPORT_ID =>
                {
                    config.allows_custom(address)
                }
                _ => config.allows_data_path(path, relay.as_ref()),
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
                "contact timeout must be greater than zero and at most 300 seconds",
            ));
        }
        Ok(())
    }

    pub async fn connect(
        &self,
        target: iroh::EndpointAddr,
        alpn: &[u8],
    ) -> Result<iroh::endpoint::Connection, ResourceContactError> {
        self.connect_until(target, alpn, self.contact_deadline())
            .await
    }

    pub(crate) async fn connect_until(
        &self,
        target: iroh::EndpointAddr,
        alpn: &[u8],
        deadline: n0_future::time::Instant,
    ) -> Result<iroh::endpoint::Connection, ResourceContactError> {
        let (connection, attempt) = self
            .connect_data_attempt(target, alpn, ContactClass::Foreground, deadline)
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

    pub(crate) fn reserve_standby(
        &self,
        eligible: &BTreeSet<iroh::EndpointId>,
        live: &BTreeSet<iroh::EndpointId>,
        idle_occupancy: usize,
    ) -> (Vec<iroh::EndpointId>, Vec<StandbyAttempt>) {
        let mut budget = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
        let now = budget.started.elapsed();
        let cancel = budget.standby.reconcile(eligible, live, now);
        let ready = budget.standby.start_ready(eligible, idle_occupancy, now);
        drop(budget);
        let attempts = ready
            .into_iter()
            .map(|dial| StandbyAttempt {
                states: self.backoff.clone(),
                dial,
            })
            .collect();
        (cancel, attempts)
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
        if deadline <= tokio::time::Instant::now() {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        let dial = {
            let mut budget = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
            let now = budget.started.elapsed();
            budget
                .standby
                .start_requested(target.id, now)
                .ok_or(std::io::ErrorKind::WouldBlock)?
        };
        let attempt = StandbyAttempt {
            states: self.backoff.clone(),
            dial,
        };
        self.connect_reserved_member(attempt, target, deadline)
            .await
    }

    pub(crate) async fn connect_reserved_member(
        &self,
        attempt: StandbyAttempt,
        target: iroh::EndpointAddr,
        deadline: tokio::time::Instant,
    ) -> std::io::Result<iroh::endpoint::MemberConnection> {
        let result = self
            .connect_member_with_class(target, deadline, ContactClass::Standby, None)
            .await;
        attempt.finish(result.is_ok());
        result
    }

    pub(crate) fn maintenance_policy(&self) -> &crate::maintenance_policy::MaintenancePolicy {
        &self.config.maintenance
    }

    pub(crate) fn install_member_session_handler(
        &self,
        handler: impl Fn(&iroh::endpoint::MemberConnection) + Send + Sync + 'static,
    ) {
        *self
            .member_session_installer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(std::sync::Arc::new(handler));
    }

    pub(crate) fn clear_member_session_handler(&self) {
        *self
            .member_session_installer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn ensure_member_session_mounted(&self, connection: &iroh::endpoint::MemberConnection) {
        let installer = self
            .member_session_installer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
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
        let deadline = deadline.min(self.contact_deadline());
        if crate::connection_budget::remaining_at(deadline, tokio::time::Instant::now()).is_none() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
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
        if !target.addrs.is_empty() {
            let supplemental: Vec<_> = target
                .addrs
                .iter()
                .filter(|addr| self.allows_data_path(addr))
                .cloned()
                .collect();
            if !supplemental.is_empty() {
                owner.supplement_in_flight_dial(target.id, supplemental);
            }
        }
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
            let mut learn_target = target;
            if !connection.has_qualified_direct()
                && let Ok(map) = self.config.relay_map_for_transport()
            {
                for url in map.urls::<Vec<_>>() {
                    if self.config.allows(url.as_str(), ResourceUse::DataRelay) {
                        learn_target.addrs.insert(iroh::TransportAddr::Relay(url));
                    }
                }
            }
            let _ =
                tokio::time::timeout_at(deadline, owner.learn_path_candidates(learn_target)).await;
            self.ensure_member_session_mounted(&connection);
            return Ok(connection);
        }
        if class == ContactClass::Foreground {
            self.wake_peer_background_backoff(target.id);
        }
        use iroh::endpoint::MemberDialSource;
        let peer = target.id;
        let mut candidates = self.contact_candidates(target, class).await?;
        let restricted =
            self.restricted_member_contacts(candidates.iter().map(|(address, _)| address));
        let mut peer_hint_relays = BTreeSet::new();
        candidates.retain(|(address, _)| match address {
            iroh::TransportAddr::Relay(url) => {
                if self.config.allows_relay_transport(url.as_str()) {
                    peer_hint_relays.insert(url.clone());
                }
                false
            }
            _ => self.allows_data_path(address),
        });
        if !self.config.udp_direct_disabled
            && let Some(info) = self.endpoint.remote_info(peer).await
        {
            candidates.extend(
                info.addrs()
                    .filter(|entry| {
                        matches!(
                            entry.addr(),
                            iroh::TransportAddr::Ip(addr)
                                if self.config.allows_direct_socket_addr(addr)
                        ) && matches!(entry.usage(), iroh::endpoint::TransportAddrUsage::Active)
                    })
                    .map(|entry| (entry.addr().clone(), MemberDialSource::Active)),
            );
        }
        use n0_watcher::Watcher;
        let local = self.endpoint.home_relay_status().get();
        let connected: Vec<RelayUrl> = local
            .iter()
            .filter(|status| status.is_connected())
            .map(|status| status.url().clone())
            .collect();
        let mut fallbacks: Vec<_> = self.config.relay_map_for_transport()?.urls();
        for url in &peer_hint_relays {
            if !fallbacks.contains(url) {
                fallbacks.push(url.clone());
            }
        }
        self.config
            .sort_relay_fallbacks(&mut fallbacks, &connected, &peer_hint_relays);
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
        let routes = if self.config.allows_member_data_relay()
            && let Some(candidates) = self
                .member_relay
                .as_ref()
                .and_then(|relay| relay.transport.candidates(peer))
        {
            use futures_util::StreamExt;
            // FIND only supplies addresses. Fusion schedules them alongside
            // the public relays under this same dial's deadline and lane cap.
            routes.with_relay_candidates(candidates.boxed())
        } else {
            routes
        };
        let rank_config = self.config.clone();
        let sig_config = self.config.clone();
        let routes = routes
            .with_relay_route_rank(move |addr| rank_config.data_relay_route_rank(addr))
            .with_signaling_route_rank(move |addr| sig_config.signaling_route_table_rank(addr))
            .with_restricted_immediate(self.config.restricted_signaling_is_rank_zero());
        let routes = if let Some(dial_side_channel) = self.config.live_override.side_channel_dialer()
        {
            let lookup_config = self.config.clone();
            let lookup_contacts = self.contacts.clone();
            routes
                .with_contact_lookup(move |lookup_peer, lookup_deadline| async move {
                    let remaining =
                        lookup_deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining < Duration::from_millis(250) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "insufficient dial budget for backup signaling",
                        ));
                    }
                    let max_lookup = Duration::from_millis(
                        lookup_config.maintenance.contact_timeout_ms.clamp(600, 3500),
                    );
                    let sc_budget = (remaining * 2 / 3)
                        .max(Duration::from_millis(350))
                        .min(max_lookup)
                        .min(remaining);
                    let (direct_addrs, home_relay) =
                        dial_side_channel(lookup_peer, sc_budget).await?;
                    let mut learned = Vec::new();
                    for addr in direct_addrs {
                        if !lookup_config.udp_direct_disabled
                            && lookup_config.allows_direct_socket_addr(&addr)
                        {
                            learned.push(iroh::TransportAddr::Ip(addr));
                        }
                        if !lookup_config.tcp_direct_disabled
                            && lookup_config.allows_direct_socket_addr(&addr)
                        {
                            learned.push(iroh::TransportAddr::Custom(
                                crate::tcp_transport::TcpTransport::address(addr),
                            ));
                        }
                    }
                    if let Some(relay_url) = home_relay
                        && lookup_config.allows_relay_transport(relay_url.as_str())
                    {
                        learned.push(iroh::TransportAddr::Relay(relay_url));
                    }
                    if !learned.is_empty() {
                        lookup_contacts.add_endpoint_info(iroh::address_lookup::EndpointInfo::from(
                            iroh::EndpointAddr::new(lookup_peer)
                                .with_addrs(learned.iter().cloned()),
                        ));
                    }
                    Ok(learned)
                })
                .with_contact_lookup_immediate(self.config.side_channel_signaling_precedes_iroh())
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

    /// Bounded cold-start candidate readiness gate (`MIO-82` / `P6`):
    /// When the node has just booted with configured external signaling relays,
    /// zero cached direct IP routes for `eligible` peers, and neither a connected
    /// Home Relay nor an observed UDP sample yet, wait up to `1200ms` for external
    /// signaling or observation readiness before firing the first background dial.
    pub(crate) async fn wait_cold_start_background_readiness(
        &self,
        eligible: &std::collections::BTreeSet<iroh::EndpointId>,
    ) {
        use n0_watcher::Watcher;
        if !self.endpoint.home_relay_signaling_enabled() {
            return;
        }
        let configured_relays = self
            .config
            .relay_map_for_transport()
            .map(|m| !m.urls::<Vec<_>>().is_empty())
            .unwrap_or(false);
        if !configured_relays {
            return;
        }
        for &peer in eligible {
            if self
                .endpoint
                .remote_info(peer)
                .await
                .is_some_and(|info| info.addrs().any(|e| e.addr().is_ip()))
            {
                return;
            }
            if let Some(contacts) = &self.member_contacts
                && contacts
                    .candidates(peer)
                    .await
                    .is_ok_and(|list| list.iter().any(|(addr, _)| addr.is_ip()))
            {
                return;
            }
        }
        let mut relay_watch = self.endpoint.home_relay_status();
        let mut obs_watch = self.endpoint.udp_observation();
        if relay_watch.get().iter().any(|s| s.is_connected())
            || matches!(
                &obs_watch.get(),
                iroh::endpoint::UdpObservation::Fresh { addresses, .. } if !addresses.is_empty()
            )
        {
            return;
        }
        let _ = tokio::time::timeout(Duration::from_millis(1200), async {
            loop {
                tokio::select! {
                    changed = relay_watch.updated() => {
                        if changed.is_err() || relay_watch.get().iter().any(|s| s.is_connected()) {
                            break;
                        }
                    }
                    changed = obs_watch.updated() => {
                        if changed.is_err()
                            || matches!(
                                &obs_watch.get(),
                                iroh::endpoint::UdpObservation::Fresh { addresses, .. }
                                    if !addresses.is_empty()
                            )
                        {
                            break;
                        }
                    }
                }
            }
        })
        .await;
    }

    /// Periodically feed permitted higher-ranked `DataRelay` candidates (`ExternalRelay`
    /// and `MID1` `PreferredPeer` / `MemberOpportunistic`) into live relay-only sessions
    /// so sessions autonomously upgrade to higher-priority `policy.data_relays` entries
    /// as they come online (`MIO-87`).
    pub(crate) async fn nudge_relay_only_data_upgrades(&self) {
        use futures_util::StreamExt;
        let Some((owner, gate)) = &self.member_fusion else {
            return;
        };
        let relay_only: Vec<_> = gate
            .live_member_connections()
            .into_iter()
            .filter(|conn| {
                !conn
                    .paths()
                    .iter()
                    .any(|p| p.remote_addr().is_ip() && p.stats().acknowledgment.is_some())
            })
            .collect();
        if relay_only.is_empty() {
            return;
        }
        let external_relays: Vec<RelayUrl> = self
            .config
            .relay_map_for_transport()
            .map(|m| {
                m.urls::<Vec<_>>()
                    .into_iter()
                    .filter(|u| self.config.allows(u.as_str(), ResourceUse::DataRelay))
                    .collect()
            })
            .unwrap_or_default();
        for conn in relay_only {
            let peer = conn.remote_id();
            let mut candidates: Vec<iroh::TransportAddr> = external_relays
                .iter()
                .cloned()
                .map(iroh::TransportAddr::Relay)
                .collect();
            if self.config.allows_member_data_relay()
                && let Some(mut stream) = self
                    .member_relay
                    .as_ref()
                    .and_then(|relay| relay.transport.candidates(peer))
            {
                let _ = tokio::time::timeout(Duration::from_millis(150), async {
                    while candidates.len() < external_relays.len() + 4 {
                        let Some(addr) = stream.next().await else {
                            break;
                        };
                        candidates.push(iroh::TransportAddr::Custom(addr));
                    }
                })
                .await;
            }
            if candidates.is_empty() {
                continue;
            }
            candidates.sort_by_key(|addr| self.config.data_relay_route_rank(addr));
            let target = iroh::EndpointAddr::new(peer).with_addrs(candidates);
            let _ = tokio::time::timeout(
                Duration::from_millis(800),
                owner.learn_path_candidates(target),
            )
            .await;
        }
    }

    fn restricted_member_contacts<'a>(
        &self,
        addresses: impl IntoIterator<Item = &'a iroh::TransportAddr>,
    ) -> Vec<iroh_base::CustomAddr> {
        addresses
            .into_iter()
            .filter_map(|route| match route {
                iroh::TransportAddr::Custom(address)
                    if self.config.allows_member_contact_carrier(address) =>
                {
                    Some(address.clone())
                }
                _ => None,
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub(crate) fn has_healthy_relay(&self) -> bool {
        use n0_watcher::Watcher;
        self.endpoint
            .home_relay_status()
            .get()
            .iter()
            .any(|status| {
                status.is_connected() && self.config.allows_relay_transport(status.url().as_str())
            })
            || self
                .endpoint
                .relay_statuses()
                .get()
                .into_iter()
                .any(|(url, status)| {
                    status.is_connected() && self.config.allows_relay_transport(url.as_str())
                })
    }

    pub(crate) fn offline_failure_count(&self, id: iroh::EndpointId) -> u32 {
        let budget = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
        let bg = budget
            .contacts
            .get(&(id, ContactClass::Background))
            .map_or(0, |state| state.failures);
        let standby = budget.standby.consecutive_failures(id);
        bg.max(standby)
    }

    fn saved_candidate_policy(
        &self,
        peer: iroh::EndpointId,
        class: ContactClass,
    ) -> crate::member_contacts::SavedCandidatePolicy {
        crate::member_contacts::SavedCandidatePolicy {
            background: matches!(class, ContactClass::Standby | ContactClass::Background),
            consecutive_failures: self.offline_failure_count(peer),
            healthy_relay_reachable: self.has_healthy_relay(),
        }
    }

    async fn contact_candidates(
        &self,
        mut target: iroh::EndpointAddr,
        class: ContactClass,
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
            let policy = self.saved_candidate_policy(target.id, class);
            candidates.extend(contacts.candidates_with_policy(target.id, policy).await?);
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
                    .relay_map_for_transport()?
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

    /// Connect a control-only protocol reusing an already-reserved `ContactAttempt`
    /// without recording backoff on failure, so multi-ALPN fallback (such as
    /// `POLICY_SYNC_ALPN` -> `POLICY_RESCUE_ALPN`) shares one attempt budget.
    pub(crate) async fn connect_control_on_attempt_until(
        &self,
        target: iroh::EndpointAddr,
        alpn: &[u8],
        attempt: &ContactAttempt,
        deadline: n0_future::time::Instant,
    ) -> Result<crate::control_protocol::ControlOwner, ResourceContactError> {
        let effective_deadline = deadline.min(attempt.deadline());
        let delivery = match self
            .connect_delivery_inner(target, alpn, attempt.class(), true, effective_deadline, None)
            .await
        {
            Ok(delivery) => delivery,
            Err(ContactDeliveryError::PathBudget(error))
            | Err(ContactDeliveryError::AdmissionDeadline(error)) => {
                return Err(ResourceContactError::PathBudget(error));
            }
            Err(ContactDeliveryError::Failed(cause)) => {
                return Err(ResourceContactError::TemporarilyUnreachable {
                    retry_after: Duration::ZERO,
                    cause: Some(cause),
                });
            }
            Err(ContactDeliveryError::Configuration(error)) => {
                return Err(ResourceContactError::Configuration(error));
            }
        };
        delivery
            .control()
            .map_err(|error| ResourceContactError::TemporarilyUnreachable {
                retry_after: Duration::ZERO,
                cause: Some(error.to_string()),
            })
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
    /// but must never register this identity on an active relay.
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
        target.port_mapping = PortMapping::disabled();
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
        let attempt = self.begin_contact_attempt_until(target.id, class, deadline)?;
        match self
            .connect_delivery_inner(target, alpn, class, control_only, deadline, migration)
            .await
        {
            Ok(connection) => Ok((connection, attempt)),
            Err(ContactDeliveryError::PathBudget(error)) => {
                attempt.release_without_backoff();
                Err(ResourceContactError::PathBudget(error))
            }
            Err(ContactDeliveryError::AdmissionDeadline(error)) => {
                attempt.failed(error.to_string());
                Err(ResourceContactError::PathBudget(error))
            }
            Err(ContactDeliveryError::Failed(cause)) => Err(attempt.failed(cause)),
            Err(ContactDeliveryError::Configuration(error)) => {
                attempt.release_without_backoff();
                Err(ResourceContactError::Configuration(error))
            }
        }
    }

    async fn connect_delivery_inner(
        &self,
        target: iroh::EndpointAddr,
        alpn: &[u8],
        class: ContactClass,
        control_only: bool,
        deadline: n0_future::time::Instant,
        migration: Option<std::sync::Arc<crate::connection_coordinator::MigrationWireContext>>,
    ) -> Result<crate::connection_coordinator::ConnectionDelivery, ContactDeliveryError> {
        use crate::connection_coordinator::{AttemptContext, ConnectError, SessionPurpose};
        let purpose = SessionPurpose::from_alpn(alpn);
        let peer = target.id;
        let candidates = tokio::time::timeout(
            deadline.saturating_duration_since(n0_future::time::Instant::now()),
            self.contact_candidates(target, class),
        )
        .await
        .map_err(|_| {
            if purpose == Some(SessionPurpose::AdmissionRequest) {
                ContactDeliveryError::AdmissionDeadline(ConnectError::DeadlineExceeded)
            } else {
                ContactDeliveryError::Failed("bounded contact attempt timed out".into())
            }
        })?
        .map_err(|error| ContactDeliveryError::Failed(error.to_string()))?;
        let mut target = iroh::EndpointAddr::new(peer)
            .with_addrs(candidates.into_iter().map(|(address, _)| address));
        target.addrs.retain(|addr| match addr {
            iroh::TransportAddr::Relay(url) => self.config.allows_relay_transport(url.as_str()),
            iroh::TransportAddr::Custom(addr) => self.config.allows_custom(addr),
            _ => true,
        });
        let race_relays = purpose == Some(SessionPurpose::MemberBusiness) && !control_only;
        // The member business coordinator gives the peer's addresses a head
        // start over locally configured rendezvous hints.
        if !race_relays {
            self.add_configured_relays(&mut target)
                .map_err(ContactDeliveryError::Configuration)?;
        }
        if purpose.is_some() {
            // An active UDP binding learned on another connection normally races
            // the relay. Give a preferred peer relay the same bounded head start
            // as the coordinator's staggered relays, without removing IP fallback.
            let mut endpoint = self.endpoint.clone();
            if race_relays
                && self.config.path_selection.preference
                    == crate::path_selection::PathPreference::PreferRelay
                && target.relay_urls().next().is_some()
            {
                let now = n0_future::time::Instant::now();
                let delay =
                    (deadline.saturating_duration_since(now) / 4).min(Duration::from_millis(250));
                endpoint = endpoint.with_ip_bootstrap_not_before(now + delay);
            }
            let mut coordinator = self.coordinator_for(endpoint).with_migration(
                migration.map(|context| context as std::sync::Arc<dyn std::any::Any + Send + Sync>),
            );
            if race_relays {
                use n0_watcher::Watcher;
                let current = self.endpoint.home_relay_status().get();
                let connected: Vec<RelayUrl> = current
                    .iter()
                    .filter(|status| status.is_connected())
                    .map(|status| status.url().clone())
                    .collect();
                let mut fallbacks: Vec<_> = self
                    .config
                    .relay_map_for_transport()
                    .map_err(ContactDeliveryError::Configuration)?
                    .urls();
                self.config
                    .sort_relay_fallbacks(&mut fallbacks, &connected, &BTreeSet::new());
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
                Ok(connection) => Ok(connection),
                Err(
                    error @ (ConnectError::PathDeferred { .. } | ConnectError::LocalNatBudget(_)),
                ) => Err(ContactDeliveryError::PathBudget(error)),
                Err(error @ ConnectError::DeadlineExceeded)
                    if purpose == Some(SessionPurpose::AdmissionRequest) =>
                {
                    Err(ContactDeliveryError::AdmissionDeadline(error))
                }
                Err(error) => Err(ContactDeliveryError::Failed(error.to_string())),
            };
        }
        // Candidate reads may have spent the remainder. timeout(0, ...) can
        // still poll a ready connect future, so refuse before starting it.
        if crate::connection_budget::remaining_at(deadline, n0_future::time::Instant::now())
            .is_none()
        {
            return Err(ContactDeliveryError::Failed(
                "bounded contact attempt timed out".into(),
            ));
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
            Ok(Ok(connection)) => return Ok(connection),
            Ok(Err(error)) => error,
            Err(_) => "bounded contact attempt timed out".to_owned(),
        };
        Err(ContactDeliveryError::Failed(cause))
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
        crate::connection_budget::contact_deadline_from(started, self.timeout, None)
    }

    pub(crate) fn remember(&self, target: iroh::EndpointAddr, class: ContactClass) {
        let existing = self
            .contacts
            .get_endpoint_info(target.id)
            .map(|info| info.into_endpoint_addr());
        let (has_new_any, has_new_direct) = remember_has_new_addrs(existing.as_ref(), &target);
        if has_new_direct {
            self.reset_contact(target.id, class);
            if class != ContactClass::Standby {
                self.reset_contact(target.id, ContactClass::Standby);
            }
        } else if has_new_any && class != ContactClass::Standby {
            self.reset_contact(target.id, class);
        }
        if existing.as_ref() != Some(&target) {
            self.contacts.set_endpoint_info(target);
        }
    }

    pub(crate) fn reset_contact(&self, id: iroh::EndpointId, class: ContactClass) {
        let mut budget = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
        if class == ContactClass::Standby {
            budget.standby.reset_retry(id);
        } else {
            budget.reset(id, class);
        }
    }

    /// Immediately clear offline `Background`/`Standby` backoff for `id` and
    /// request immediate management reconciliation (e.g. inbound session mount,
    /// fresh side-channel Query/Offer, or interactive foreground dial).
    pub(crate) fn wake_peer_background_backoff(&self, id: iroh::EndpointId) {
        self.backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .wake_peer_background(id);
    }

    /// Immediately clear offline `Background`/`Standby` backoff for every peer
    /// and schedule reconciliation after a local network generation switch.
    pub(crate) fn wake_all_background_backoff(&self) {
        self.backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .wake_all_background();
    }

    pub(crate) fn notify_member_session_closed(&self) {
        self.backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .notify_wake();
    }

    pub(crate) fn subscribe_background_wake(&self) -> tokio::sync::watch::Receiver<u64> {
        self.backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .wake_events
            .subscribe()
    }

    pub(crate) fn wake_generation(&self) -> u64 {
        *self
            .backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .wake_events
            .borrow()
    }

    pub(crate) fn take_sync_wake_state(&self) -> (BTreeSet<iroh::EndpointId>, u64) {
        let mut budget = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
        let peers = std::mem::take(&mut budget.pending_sync_peers);
        let generation = budget.sync_all_generation;
        (peers, generation)
    }

    pub(crate) fn offline_backed_off(&self, id: iroh::EndpointId) -> bool {
        let mut budget = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        budget.sweep(now);
        let bg_waiting = budget
            .contacts
            .get(&(id, ContactClass::Background))
            .is_some_and(|state| state.in_flight || state.retry_at.is_some_and(|at| at > now));
        let standby_backing_off = budget.standby.is_backing_off(id, budget.started.elapsed());
        bg_waiting || standby_backing_off
    }

    pub(crate) fn next_background_retry_delay(
        &self,
        peers: &BTreeSet<iroh::EndpointId>,
    ) -> Option<Duration> {
        if peers.is_empty() {
            return None;
        }
        let mut budget = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        budget.sweep(now);
        let elapsed = budget.started.elapsed();
        let mut shortest: Option<Duration> = None;
        for &peer in peers {
            if let Some(at) = budget
                .contacts
                .get(&(peer, ContactClass::Background))
                .and_then(|state| state.retry_at)
                .filter(|&at| at > now)
            {
                let delay = at.saturating_duration_since(now);
                shortest = Some(shortest.map_or(delay, |cur| cur.min(delay)));
            }
            if let Some(at) = budget.standby.retry_at(peer).filter(|&at| at > elapsed) {
                let delay = at.saturating_sub(elapsed);
                shortest = Some(shortest.map_or(delay, |cur| cur.min(delay)));
            }
        }
        shortest
    }

    pub(crate) fn last_contact_cause(
        &self,
        id: iroh::EndpointId,
        class: ContactClass,
    ) -> Option<String> {
        self.backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contacts
            .get(&(id, class))
            .and_then(|state| state.cause.clone())
    }

    pub(crate) fn member_retry_after(&self, id: iroh::EndpointId, cause: String) -> Duration {
        let mut states = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        states.sweep(now);
        // A recovery deadline can expire without a failed foreground dial.
        // Respect either cooldown, but never charge that timeout to a new
        // foreground operation (e.g. policy sync after connectivity returns).
        if let Some(delay) = [ContactClass::Foreground, ContactClass::Recovery]
            .into_iter()
            .filter_map(|class| states.contacts.get(&(id, class))?.retry_at)
            .filter_map(|at| at.checked_duration_since(now))
            .max()
        {
            return delay;
        }
        let state = states
            .contacts
            .entry((id, ContactClass::Recovery))
            .or_default();
        match state.failed(cause) {
            ResourceContactError::TemporarilyUnreachable { retry_after, .. } => retry_after,
            _ => unreachable!("contact failure returns its existing retry interval"),
        }
    }

    /// Missing peers are ready. None means wait for the in-flight owner;
    /// Some(at) means retry at the monotonic deadline unless reset earlier.
    pub(crate) fn background_contact_schedule(
        &self,
    ) -> (
        BTreeMap<iroh::EndpointId, Option<Instant>>,
        tokio::sync::watch::Receiver<()>,
    ) {
        let mut budget = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        budget.sweep(now);
        let mut waiting = BTreeMap::new();
        for (&(peer, class), state) in &budget.contacts {
            if class == ContactClass::Background {
                if state.in_flight {
                    waiting.insert(peer, None);
                } else if let Some(at) = state.retry_at.filter(|at| *at > now) {
                    waiting.insert(peer, Some(at));
                }
            }
        }
        (waiting, budget.changes.subscribe())
    }

    pub(crate) fn contact_ready(&self, id: iroh::EndpointId, class: ContactClass) -> bool {
        let budget = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
        if class == ContactClass::Standby {
            return budget.standby.contact_ready(id, budget.started.elapsed());
        }
        budget.contacts.get(&(id, class)).is_none_or(|state| {
            !state.in_flight && state.retry_at.is_none_or(|at| at <= Instant::now())
        })
    }

    pub(crate) fn contact_ready_at(
        &self,
        id: iroh::EndpointId,
        class: ContactClass,
        now: n0_future::time::Instant,
    ) -> Option<n0_future::time::Instant> {
        let now_std: Instant = now.into();
        let budget = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
        match budget.contacts.get(&(id, class)) {
            None => Some(now),
            Some(state) if state.in_flight => None,
            Some(state) => Some(
                state
                    .retry_at
                    .map_or(now, |at| n0_future::time::Instant::from_std(at.max(now_std))),
            ),
        }
    }

    pub async fn close(self) {
        self.endpoint.close().await;
        if let Some(contacts) = &self.member_contacts
            && let Err(error) = contacts.flush_async().await
        {
            tracing::warn!(%error, "could not flush member contacts at shutdown");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ContactObservationQueue, MAX_PENDING_CONTACT_OBSERVATIONS, NonZeroU16, PortMapping,
        Resource, ResourceConfig, ResourceTable, ResourceUse, SignedResourceTable, SigningKey,
        resource_origin,
    };
    use std::time::Duration;

    #[test]
    fn contact_cleanup_keeps_live_owners_and_expires_only_idle_failures() {
        use super::{ContactAttempt, ContactBudget, ContactClass};
        use std::{
            sync::{Arc, Mutex},
            time::Instant,
        };

        let states = Arc::new(Mutex::new(ContactBudget::new(None)));
        let class = ContactClass::Background;
        let begin = |seed| {
            let id = iroh::SecretKey::from_bytes(&[seed; 32]).public();
            ContactAttempt::begin(
                &states,
                id,
                class,
                tokio::time::Instant::now() + Duration::from_secs(5),
            )
        };
        let live = begin(1).unwrap();
        let failed = begin(2).unwrap();
        let _ = failed.failed("unreachable".into());
        drop(failed);
        for id in 3..=128 {
            begin(id).unwrap().succeeded();
        }
        assert_eq!(states.lock().unwrap().contacts.len(), 2);
        // Active backoff must NOT be prematurely swept within 600s (>= 2 * 300s cap).
        states
            .lock()
            .unwrap()
            .sweep(Instant::now() + Duration::from_secs(600));
        assert_eq!(states.lock().unwrap().contacts.len(), 2);
        // Idle failures expire only after the 900s sweep window elapses.
        states
            .lock()
            .unwrap()
            .sweep(Instant::now() + Duration::from_secs(960));
        assert_eq!(states.lock().unwrap().contacts.len(), 1);
        assert!(begin(1).is_err());
        live.succeeded();
        drop(live);
        assert!(states.lock().unwrap().contacts.is_empty());
    }

    #[test]
    fn cancelled_contact_attempt_drop_preserves_and_advances_offline_backoff() {
        use super::{ContactAttempt, ContactBudget, ContactClass};
        use std::{
            sync::{Arc, Mutex},
            time::Instant,
        };

        let states = Arc::new(Mutex::new(ContactBudget::new(None)));
        let peer_existing = iroh::SecretKey::from_bytes(&[41; 32]).public();
        let peer_first = iroh::SecretKey::from_bytes(&[42; 32]).public();
        let begin = |peer| {
            ContactAttempt::begin(
                &states,
                peer,
                ContactClass::Background,
                tokio::time::Instant::now() + Duration::from_secs(5),
            )
        };

        // 1. Peer already had an offline failure; its retry timer elapsed so a
        // new attempt begins, then gets cancelled (dropped without succeeded/failed).
        let first = begin(peer_existing).unwrap();
        let _ = first.failed("offline".into());
        drop(first);
        {
            let mut budget = states.lock().unwrap();
            let entry = budget
                .contacts
                .get_mut(&(peer_existing, ContactClass::Background))
                .expect("backoff entry retained");
            assert_eq!(entry.failures, 1);
            entry.retry_at = Some(Instant::now() - Duration::from_secs(1));
        }

        let cancelled = begin(peer_existing).unwrap();
        drop(cancelled);
        {
            let budget = states.lock().unwrap();
            let entry = budget
                .contacts
                .get(&(peer_existing, ContactClass::Background))
                .expect("cancelled attempt must not remove backoff entry");
            assert!(!entry.in_flight);
            assert_eq!(entry.failures, 2);
            assert!(
                entry.retry_at.is_some_and(|at| at > Instant::now()),
                "cancelled attempt must re-arm future retry_at instead of resetting backoff"
            );
        }
        assert!(
            begin(peer_existing).is_err(),
            "immediate retry after cancelled attempt must be blocked by backoff"
        );

        // 2. First attempt for a fresh peer (failures == 0) or Foreground class
        // cancelled before completion does NOT falsely poison immediate retries.
        let initial_cancelled = begin(peer_first).unwrap();
        drop(initial_cancelled);
        assert!(
            begin(peer_first).is_ok(),
            "fresh peer with failures == 0 must remain eligible after preempted initial attempt"
        );
        let fg = ContactAttempt::begin(
            &states,
            peer_existing,
            ContactClass::Foreground,
            tokio::time::Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        drop(fg);
        assert!(
            ContactAttempt::begin(
                &states,
                peer_existing,
                ContactClass::Foreground,
                tokio::time::Instant::now() + Duration::from_secs(5),
            )
            .is_ok(),
            "cancelled Foreground attempt must not arm backoff"
        );
    }

    #[test]
    fn sort_relay_fallbacks_enforces_data_relay_rank_over_connected_signaling_relay() {
        use iroh::RelayUrl;
        use miocube_core::path_selection::{RelayPriorityEntry, RelayPriorityPolicy};
        use std::collections::BTreeSet;

        let custom_data: RelayUrl = "https://custom-data.example.test/".parse().unwrap();
        let pool_ap: RelayUrl = "https://ap.official.example.test/".parse().unwrap();
        let pool_us: RelayUrl = "https://us.official.example.test/".parse().unwrap();
        let sig_only_primary: RelayUrl = "https://sig-primary.example.test/".parse().unwrap();
        let sig_only_backup: RelayUrl = "https://sig-backup.example.test/".parse().unwrap();

        let mut config = ResourceConfig::default();
        config.relay_priority = RelayPriorityPolicy::from_ordered_relays([
            RelayPriorityEntry::ExternalRelay(custom_data.clone()),
            RelayPriorityEntry::ExternalRelayGroup(vec![pool_ap.clone(), pool_us.clone()]),
        ]);
        config.signaling_relay_groups.insert(
            resource_origin(sig_only_primary.as_str()).unwrap(),
            0,
        );
        config.signaling_relay_groups.insert(
            resource_origin(sig_only_backup.as_str()).unwrap(),
            1,
        );

        // Even though `sig_only_backup` and `pool_ap` are already connected while
        // `custom_data` is NOT connected yet, `custom_data` (rank 0) MUST come first,
        // followed by rank-1 pool (with already-connected `pool_ap` ahead of `pool_us`),
        // followed by signaling-only relays in `signaling_relay_group` table order.
        let connected = vec![sig_only_backup.clone(), pool_ap.clone()];
        let mut fallbacks = vec![
            sig_only_backup.clone(),
            pool_us.clone(),
            sig_only_primary.clone(),
            pool_ap.clone(),
            custom_data.clone(),
        ];
        config.sort_relay_fallbacks(&mut fallbacks, &connected, &BTreeSet::new());
        assert_eq!(
            fallbacks,
            vec![
                custom_data.clone(),
                pool_ap.clone(),
                pool_us.clone(),
                sig_only_primary.clone(),
                sig_only_backup.clone(),
            ]
        );

        // Among relays sharing the same rank (official pool), a peer-advertised hint
        // wins before another unconnected peer in the same rank, without preempting rank 0.
        let mut peer_hints = BTreeSet::new();
        peer_hints.insert(pool_us.clone());
        let mut with_hints = vec![pool_ap.clone(), pool_us.clone(), custom_data.clone()];
        config.sort_relay_fallbacks(&mut with_hints, &connected, &peer_hints);
        assert_eq!(with_hints, vec![custom_data, pool_us, pool_ap]);
    }

    #[test]
    fn member_signaling_and_side_channel_precedence_respect_policy_table_order() {
        let config = ResourceConfig::default();
        let member_sig_addr =
            iroh_base::CustomAddr::from_parts(crate::member_transport::TRANSPORT_ID, &[1; 16]);
        assert!(config.allows_member_contact_carrier(&member_sig_addr));
        assert!(config.allows_member_data_relay());

        // Disabling MemberRelay in policy.signaling stops member signaling carriers
        // while keeping MemberRelay DataRelay governed independently.
        let mut live_next = config.clone();
        live_next.member_signaling_disabled = true;
        live_next.member_data_relay_disabled = false;
        live_next.side_channel_signaling_rank = Some(0);
        live_next
            .signaling_relay_groups
            .insert("https://relay.example.test".into(), 1);
        config.install_live_override(live_next);

        assert!(config.is_member_signaling_disabled());
        assert!(!config.allows_member_contact_carrier(&member_sig_addr));
        assert!(config.allows_member_data_relay());
        assert!(
            config.side_channel_signaling_precedes_iroh(),
            "side-channel at rank 0 must precede Iroh relay at rank 1"
        );

        // When Iroh signaling precedes side-channel, immediate side-channel lookup is false.
        let mut iroh_first = ResourceConfig::default();
        iroh_first.side_channel_signaling_rank = Some(2);
        iroh_first
            .signaling_relay_groups
            .insert("https://relay.example.test".into(), 0);
        assert!(!iroh_first.side_channel_signaling_precedes_iroh());

        // When no Iroh signaling relay is configured, side-channel is immediate.
        let mut side_channel_only = ResourceConfig::default();
        side_channel_only.side_channel_signaling_rank = Some(0);
        assert!(side_channel_only.side_channel_signaling_precedes_iroh());
    }

    #[test]
    fn contact_backoff_caps_at_300s_with_jitter_and_sweep_retains_active_ladder() {
        use super::{CONTACT_BACKOFF_CAP_SECS, ContactBackoff, ContactBudget, ContactClass};

        let mut backoff = ContactBackoff::default();
        let expected_base = [1u64, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300, 300];
        for base_secs in expected_base {
            let err = backoff.failed("offline".into());
            let super::ResourceContactError::TemporarilyUnreachable { retry_after, .. } = err
            else {
                panic!("expected TemporarilyUnreachable");
            };
            let min_ms = base_secs * 1_000 * 80 / 100;
            let max_ms = base_secs * 1_000 * 120 / 100;
            assert!(
                retry_after >= Duration::from_millis(min_ms)
                    && retry_after <= Duration::from_millis(max_ms),
                "base={base_secs}s retry_after={retry_after:?} outside ±20% jitter"
            );
        }
        assert_eq!(CONTACT_BACKOFF_CAP_SECS, 300);

        let mut budget = ContactBudget::new(None);
        let peer = iroh::SecretKey::from_bytes(&[9; 32]).public();
        let _ = budget
            .contacts
            .entry((peer, ContactClass::Background))
            .or_default()
            .failed("offline".into());
        let retry_at = budget.contacts[&(peer, ContactClass::Background)]
            .retry_at
            .unwrap();
        budget.sweep(retry_at + Duration::from_secs(600));
        assert!(
            budget
                .contacts
                .contains_key(&(peer, ContactClass::Background)),
            "600s sweep must not clear active backoff"
        );
        budget.sweep(retry_at + Duration::from_secs(901));
        assert!(
            !budget
                .contacts
                .contains_key(&(peer, ContactClass::Background)),
            "idle backoff should expire after 900s"
        );
    }

    #[tokio::test]
    async fn idempotent_remember_preserves_standby_backoff_while_wakeups_clear_it() {
        use super::{ContactAttempt, ContactClass, LanDiscovery};
        use crate::native_network::NativeNetwork;
        use std::net::Ipv4Addr;

        let dir = tempfile::tempdir().unwrap();
        let node = NativeNetwork::create(dir.path().join("node"))
            .await
            .unwrap();
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(vec![]);
        config.tcp_direct_disabled = true;
        config.lan_discovery = LanDiscovery::Disabled;
        config.port_mapping = PortMapping::disabled();
        node.save_resource_configuration(&config).unwrap();
        let resources = node
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let peer = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let addr = iroh::EndpointAddr::new(peer)
            .with_ip_addr("198.51.100.20:41000".parse().unwrap());
        resources.remember(addr.clone(), ContactClass::Background);

        // Put both Background and Standby into backoff.
        let bg_attempt = ContactAttempt::begin(
            &resources.backoff,
            peer,
            ContactClass::Background,
            n0_future::time::Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        let _ = bg_attempt.failed("offline".into());
        drop(bg_attempt);
        let (_, ready) = resources.reserve_standby(&[peer].into(), &Default::default(), 0);
        assert_eq!(ready.len(), 1);
        ready[0].finish(false);
        assert!(!resources.contact_ready(peer, ContactClass::Standby));
        assert!(!resources.contact_ready(peer, ContactClass::Background));
        assert!(resources.offline_backed_off(peer));

        // Idempotent replay of the exact same address must NOT reset Standby or Background backoff.
        resources.remember(addr.clone(), ContactClass::Background);
        resources.remember(addr.clone(), ContactClass::Standby);
        assert!(!resources.contact_ready(peer, ContactClass::Standby));
        assert!(!resources.contact_ready(peer, ContactClass::Background));

        // Relay-only observation with no new direct address must NOT reset Standby backoff.
        let relay_only = iroh::EndpointAddr::new(peer)
            .with_relay_url("https://relay.example.test/".parse().unwrap());
        resources.remember(relay_only, ContactClass::Background);
        assert!(!resources.contact_ready(peer, ContactClass::Standby));

        // Inbound / side-channel wakeup immediately clears both Background & Standby backoff
        // and schedules immediate reconciliation.
        resources.wake_peer_background_backoff(peer);
        assert!(resources.contact_ready(peer, ContactClass::Standby));
        assert!(resources.contact_ready(peer, ContactClass::Background));
        assert!(!resources.offline_backed_off(peer));
        let (pending, _) = resources.take_sync_wake_state();
        assert!(pending.contains(&peer));

        // Foreground (interactive) attempt also clears Background & Standby backoff immediately.
        let bg2 = ContactAttempt::begin(
            &resources.backoff,
            peer,
            ContactClass::Background,
            n0_future::time::Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        let _ = bg2.failed("offline".into());
        drop(bg2);
        let (_, ready2) = resources.reserve_standby(&[peer].into(), &Default::default(), 0);
        ready2[0].finish(false);
        assert!(!resources.contact_ready(peer, ContactClass::Standby));
        assert!(!resources.contact_ready(peer, ContactClass::Background));
        let fg = ContactAttempt::begin(
            &resources.backoff,
            peer,
            ContactClass::Foreground,
            n0_future::time::Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        drop(fg);
        assert!(resources.contact_ready(peer, ContactClass::Standby));
        assert!(resources.contact_ready(peer, ContactClass::Background));

        resources.close().await;
        node.close().await;
    }

    #[tokio::test]
    async fn portable_resources_are_not_bounded_by_the_invitation_hint() {
        use crate::{native_network::NativeNetwork, native_node_replacement::portable_settings};
        let dir = tempfile::tempdir().unwrap();
        let node = NativeNetwork::create(dir.path().join("node"))
            .await
            .unwrap();
        let mut config = ResourceConfig::with_defaults(ResourceTable {
            revision: 1,
            resources: (20001..=20017)
                .map(|port| Resource {
                    url: format!("https://127.0.0.1:{port}/"),
                    uses: [ResourceUse::DataRelay, ResourceUse::Observation].into(),
                    limitation: String::new(),
                })
                .collect(),
        });
        config.business_channel.recovery_ms = 1500;
        config.congestion_control = Some(iroh::endpoint::CongestionControl::Cubic);
        config.disabled_uses.insert(ResourceUse::Observation);
        node.save_resource_configuration(&config).unwrap();
        let settings = portable_settings(&node).unwrap();
        assert_eq!(settings.contact.relays.len(), 17);
        assert_eq!(
            settings.contact.for_target(16).unwrap_err().kind(),
            std::io::ErrorKind::Unsupported
        );
        assert_eq!(settings.transport.business_channel.recovery_ms, 1500);
        assert_eq!(
            settings.transport.congestion_control,
            config.congestion_control
        );
        let saved: ResourceConfig = serde_json::from_value(settings.native.unwrap()).unwrap();
        assert_eq!(saved, config);
        assert!(
            saved
                .relay_map(ResourceUse::Observation)
                .unwrap()
                .is_empty()
        );
        assert_eq!(saved.relay_map(ResourceUse::DataRelay).unwrap().len(), 17);
        node.close().await;
    }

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

    #[test]
    fn port_mapping_defaults_and_json_round_trip() {
        assert_eq!(ResourceConfig::default().port_mapping, PortMapping::all());
        assert_eq!(PortMapping::default(), PortMapping::disabled());
        assert!(PortMapping::all().any_enabled());
        assert!(!PortMapping::disabled().any_enabled());

        let custom = PortMapping {
            upnp: true,
            pcp: false,
            nat_pmp: true,
        };
        let encoded = serde_json::to_string(&custom).unwrap();
        let decoded: PortMapping = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, custom);

        // Omitted fields default to false for explicit safety.
        let partial: PortMapping = serde_json::from_str(r#"{"pcp":true}"#).unwrap();
        assert_eq!(
            partial,
            PortMapping {
                upnp: false,
                pcp: true,
                nat_pmp: false,
            }
        );

        // Legacy string variants from older resources.json files migrate cleanly.
        assert_eq!(
            serde_json::from_str::<PortMapping>(r#""Disabled""#).unwrap(),
            PortMapping::disabled()
        );
        assert_eq!(
            serde_json::from_str::<PortMapping>(r#""NatPmp""#).unwrap(),
            PortMapping::all()
        );
        assert!(serde_json::from_str::<PortMapping>(r#""Unknown""#).is_err());
        assert!(
            serde_json::from_str::<PortMapping>(r#"{"natpmp":true}"#).is_err(),
            "unknown keys in PortMapping object must be rejected"
        );
    }
}

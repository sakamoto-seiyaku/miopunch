//! Node UDP configuration and live permission shared with member fusion.
mod control;
pub use control::{ControlUdpTraversal, UdpUpgrade};
pub(crate) use control::{PreparedUdpPath, RoundState};

use crate::network_maintenance::MaintenancePolicy;
use iroh::RelayMap;
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

fn round_interval(policy: &MaintenancePolicy) -> Duration {
    Duration::from_millis(policy.enhanced_udp_cooldown_ms)
}

/// Local permission and maintenance ceilings. They never shrink a legacy plan.
#[derive(Clone, Debug)]
pub struct UdpPolicy {
    pub enabled: bool,
    pub additional_observations: usize,
    pub peer_datagrams: usize,
    pub max_rounds: u8,
}

impl Default for UdpPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            additional_observations: 64,
            peer_datagrams: iroh::endpoint::nat_plan::DEFAULT_LEGACY_PEER_ALLOWANCE,
            max_rounds: 1,
        }
    }
}

/// Every snapshot of one connector observes the same switch and round fence.
/// Observation resource grants are immutable for the lifetime of a bound endpoint.
#[derive(Debug)]
pub(crate) struct UdpPermission {
    enabled: AtomicBool,
    revision: tokio::sync::watch::Sender<u64>,
}

impl UdpPermission {
    pub(crate) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub(crate) fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.revision.subscribe()
    }

    pub(crate) fn invalidate(&self) {
        self.revision.send_modify(|rev| *rev = rev.wrapping_add(1));
    }
}

/// Endpoint snapshots share the node's live UDP permission.
#[derive(Clone)]
pub struct NatConnector {
    observers: Option<RelayMap>,
    stun_observers: Vec<iroh::RelayUrl>,
    observation_limit: usize,
    peer_datagrams: usize,
    permission: Arc<UdpPermission>,
    resource_enabled: bool,
    max_rounds: u8,
    round_interval: Duration,
}

impl NatConnector {
    pub fn new(observers: Option<RelayMap>, policy: UdpPolicy) -> Self {
        Self {
            observers,
            stun_observers: Vec::new(),
            observation_limit: policy
                .additional_observations
                .min(iroh::endpoint::nat_plan::MAX_OBSERVATIONS),
            peer_datagrams: policy.peer_datagrams,
            permission: Arc::new(UdpPermission {
                enabled: AtomicBool::new(policy.enabled),
                revision: tokio::sync::watch::channel(0).0,
            }),
            resource_enabled: true,
            max_rounds: policy.max_rounds.min(32),
            round_interval: round_interval(&MaintenancePolicy::default()),
        }
    }

    /// Use the node's validated enhanced round cooldown for this connector.
    pub fn with_maintenance_policy(mut self, policy: &MaintenancePolicy) -> io::Result<Self> {
        policy.validate()?;
        self.round_interval = round_interval(policy);
        Ok(self)
    }

    pub fn set_udp_enabled(&self, enabled: bool) {
        let permission = &self.permission;
        permission.revision.send_if_modified(|rev| {
            if permission.enabled.swap(enabled, Ordering::AcqRel) == enabled {
                return false;
            }
            *rev = rev.wrapping_add(1);
            true
        });
    }

    /// Bind a resource snapshot to the same live node permission.
    pub(crate) fn for_endpoint(
        &self,
        observers: Option<RelayMap>,
        stun_observers: Vec<iroh::RelayUrl>,
        enabled: bool,
        maintenance: &MaintenancePolicy,
    ) -> io::Result<Self> {
        Self {
            observers,
            stun_observers,
            resource_enabled: enabled,
            ..self.clone()
        }
        .with_maintenance_policy(maintenance)
    }

    pub(crate) fn udp_enabled(&self) -> bool {
        self.resource_enabled && self.permission.enabled()
    }

    pub(crate) fn fusion_permission(
        &self,
        gate: &crate::admission_gate::AdmissionGate,
    ) -> Arc<UdpPermission> {
        gate.register_udp_permission(&self.permission);
        self.permission.clone()
    }

    pub(crate) fn fusion_config(
        &self,
        resources: &crate::resources::ResourceConfig,
    ) -> io::Result<iroh::endpoint::MemberUdpConfig> {
        use crate::resources::ResourceUse;

        let https = resources.https_observer_resources();
        let qad = match &self.observers {
            Some(observers) => observers.clone(),
            None => resources.relay_map(ResourceUse::Observation)?,
        };
        let stun = resources.udp_stun_resources();
        let sources_disabled = https.is_empty()
            && qad.is_empty()
            && stun.is_empty()
            && resources
                .replacement
                .as_ref()
                .unwrap_or(&resources.defaults.resources)
                .iter()
                .any(|resource| {
                    resource.uses.contains(&ResourceUse::Observation)
                        && resource
                            .url
                            .parse::<iroh::RelayUrl>()
                            .is_ok_and(|url| matches!(url.scheme(), "http" | "https" | "stun"))
                });
        let live_resources = resources.clone();
        let explicit_observers = self.observers.clone();
        let live_sources: Option<
            Arc<
                dyn Fn() -> (Vec<iroh::RelayUrl>, iroh::RelayMap, Vec<iroh::RelayUrl>)
                    + Send
                    + Sync,
            >,
        > = Some(Arc::new(move || {
            let live_https = live_resources.https_observer_resources();
            let live_qad = match &explicit_observers {
                Some(observers) => observers.clone(),
                None => live_resources
                    .relay_map(ResourceUse::Observation)
                    .unwrap_or_else(|_| iroh::RelayMap::empty()),
            };
            let live_stun = live_resources.udp_stun_resources();
            (live_https, live_qad, live_stun)
        }));
        Ok(iroh::endpoint::MemberUdpConfig {
            enabled: self.max_rounds != 0
                && !resources.udp_direct_disabled
                && !resources.disabled_uses.contains(&ResourceUse::Observation)
                && !sources_disabled,
            https,
            https_codec: crate::https_observation::default_member_https_udp_codec(),
            live_sources,
            qad,
            stun,
            observations: self.observation_limit,
            peer_datagrams: self.peer_datagrams,
            round_timeout: Duration::from_millis(resources.maintenance.contact_timeout_ms)
                .min(crate::connection_budget::MAX),
            round_interval: round_interval(&resources.maintenance),
            quality_interval: Duration::from_millis(resources.maintenance.quality_interval_ms),
        })
    }
}

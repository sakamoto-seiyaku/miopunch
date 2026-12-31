use std::{io, sync::Arc, time::Duration};

use iroh::{
    Endpoint, RelayMode, SecretKey,
    endpoint::{
        Builder, Connection, ControlConfirmation, ControlConnection, ControlExchange,
        ControlHandle, ExportKeyingMaterialError, MemberConnection, MemberDirectCandidate,
        MemberDirectPaths, MemberFusionAdmission, MemberFusionEndpoint, MemberFusionEvent,
        MemberUdpConfig, PathId, RelayResourcePolicy, RelayResourceUse, RestrictedBuilder,
        RestrictedEndpoint, presets,
    },
};
use serde_json::json;

use super::{NativeNetwork, NodeError};
use crate::{
    admission_gate::{AdmissionGate, ProtocolScope},
    connection_coordinator::{AttemptRole, connection_diagnostic::AttemptLog},
    resources::{ResourceConfig, ResourceUse},
};

/// Ordinary admitted business over the explicitly selected native fusion endpoint.
pub use crate::member_service::FUSED_MEMBER_ALPN;

impl NativeNetwork {
    /// Bind the node's ordinary member endpoint using the persisted identity,
    /// membership and contact resource permissions.
    pub async fn bind_member_fusion_endpoint(
        &self,
        setup_budget: Duration,
    ) -> Result<MemberFusionEndpoint, NodeError> {
        self.bind_member_fusion_endpoint_with(Endpoint::builder(presets::Minimal), setup_budget)
            .await
    }

    /// Bind with caller-supplied endpoint hooks and the node's fusion policy.
    pub async fn bind_member_fusion_endpoint_with(
        &self,
        builder: Builder,
        setup_budget: Duration,
    ) -> Result<MemberFusionEndpoint, NodeError> {
        let resources = self.resource_configuration()?;
        let standby = iroh::endpoint::MemberRetention::Standby(
            resources
                .maintenance
                .standby_member_limit
                .unwrap_or(usize::MAX),
        );
        let relays = resources.relay_map_for_transport()?;
        if !self.replacement_ready {
            self.gate
                .restrict_lifecycle(Some(std::collections::BTreeSet::from([
                    crate::admission_gate::ADMISSION_REQUEST_ALPN.to_vec(),
                    crate::admission_gate::PRECODE_REQUEST_ALPN.to_vec(),
                ])));
        }
        self.gate
            .register_protocol(FUSED_MEMBER_ALPN, ProtocolScope::Member);
        if resources.allows_member_data_relay() {
            self.gate
                .register_data_carrier(crate::member_transport::DATA_TRANSPORT_ID);
        }
        let (builder, tcp) = resources.configure_with_tcp(builder)?;
        let tcp = tcp.map(|transport| {
            crate::tcp_punch::TcpPunch::new(
                transport,
                resources.tcp_observation_resources(),
                resources.clone(),
            )
        });
        let relay_resources = resources.clone();
        let custom_resources = resources.clone();
        let observation_resources = resources.clone();
        let udp_config = self.udp.fusion_config(&resources)?;
        let endpoint = builder
            .secret_key(SecretKey::from_bytes(self.node_key.as_bytes()))
            .relay_mode(RelayMode::Custom(relays))
            .observation_servers(resources.relay_map(ResourceUse::Observation)?)
            .relay_resource_policy(
                RelayResourcePolicy::new(move |url, usage| {
                    let use_ = match usage {
                        RelayResourceUse::DataRelay => ResourceUse::DataRelay,
                        RelayResourceUse::Signaling => ResourceUse::Signaling,
                        RelayResourceUse::Observation => ResourceUse::Observation,
                        _ => return false,
                    };
                    relay_resources.allows(url.as_str(), use_)
                })
                .with_custom_addresses(move |address| custom_resources.allows_custom(address))
                .with_observation_addresses(move |url| {
                    observation_resources.observation_dial_addresses(url)
                }),
            )
            .member_fusion(
                FUSED_MEMBER_ALPN,
                Authorization {
                    gate: self.gate.with_message_bootstrap(),
                    resources,
                    allow_custom: false,
                    member_relay: None,
                    coordinator: None,
                    udp: self.udp.fusion_permission(&self.gate),
                    udp_config,
                    tcp,
                },
            )
            .admission_timeout(setup_budget)
            .bind_with_retention(standby)
            .await?;
        Ok(endpoint)
    }

    pub(super) async fn bind_shared_member_fusion(
        &self,
        builder: RestrictedBuilder,
        resources: &ResourceConfig,
        tcp: Option<crate::tcp_punch::TcpPunch>,
        coordinator: crate::connection_coordinator::CoordinatorHook,
        member_relay: Option<crate::shared_member_relay::MemberRelay>,
    ) -> Result<(RestrictedEndpoint, MemberFusionEndpoint), NodeError> {
        self.gate
            .register_protocol(FUSED_MEMBER_ALPN, ProtocolScope::Member);
        Ok(builder
            .bind_with_member_retention(
                FUSED_MEMBER_ALPN,
                Authorization {
                    gate: self.gate.with_message_bootstrap(),
                    resources: resources.clone(),
                    allow_custom: true,
                    member_relay,
                    coordinator: Some(coordinator),
                    udp: self.udp.fusion_permission(&self.gate),
                    udp_config: self.udp.fusion_config(resources)?,
                    tcp,
                },
                iroh::endpoint::MemberRetention::Standby(
                    resources
                        .maintenance
                        .standby_member_limit
                        .unwrap_or(usize::MAX),
                ),
            )
            .await?)
    }
}

impl crate::resources::ResourceEndpoint {
    pub(crate) fn install_member_repair(self: &Arc<Self>) {
        let (fusion, gate) = self.member_fusion.as_ref().expect("fused endpoint").clone();
        let weak_resources = Arc::downgrade(self);
        let original_resources = weak_resources.clone();
        let original_gate = gate.clone();
        fusion.set_repair_exchange(move |original, stream, initiator, deadline, cancel| {
            let resources = original_resources.clone();
            let gate = original_gate.clone();
            async move {
                let resources = resources
                    .upgrade()
                    .ok_or(std::io::ErrorKind::NotConnected)?;
                let result = crate::connection_recovery::recover_original_exchange(
                    &gate, &resources, &original, &stream, initiator, deadline, cancel,
                )
                .await?;
                Ok((result.path, result.probe_watermark))
            }
        });
        fusion.set_repair_contact(move |original, contact, deadline, cancel| {
            let resources = weak_resources.clone();
            let gate = gate.clone();
            async move {
                if let Some(resources) = resources.upgrade() {
                    use crate::connection_coordinator::{
                        AttemptRole, connection_diagnostic::AttemptLog,
                    };
                    let mut log = AttemptLog::new(AttemptRole::Initiator, "member_fusion_repair")
                        .with_peer(original.remote_id());
                    log.original = Some(original.stable_id());
                    let phase = log.phase("repair", json!({"originalSide":format!("{:?}", original.side()),
                        "budgetMs":deadline.saturating_duration_since(tokio::time::Instant::now()).as_millis()}));
                    let result = crate::connection_recovery::recover_member_path(
                        &gate, &resources, &original, contact, deadline, cancel,
                    )
                    .await;
                    match result {
                        Ok(path) => phase.finish_with("succeeded", json!({"path":path.path,
                            "pathId":path.path_id,"probeWatermark":path.probe_watermark,
                            "controlStableId":path.control_stable_id,"peerConfirmed":path.peer_confirmed})),
                        Err(error) => phase.finish_with("failed", json!({"error":error.to_string()})),
                    }
                }
            }
        });
    }

    pub(crate) async fn serve_member_repair(&self, control: &ControlConnection) -> io::Result<()> {
        let (_, gate) = self.member_fusion.as_ref().expect("fused endpoint");
        let result =
            crate::connection_recovery::serve_path_recovery(gate, self, control, true).await;
        control.close(0u32.into(), b"member path repair ended");
        result
    }
}

/// Cross-peer diagnostic identifier derived from this authenticated QUIC attempt.
/// The TLS exporter label is reserved for diagnostics.
pub fn member_fusion_attempt_id(
    connection: &MemberConnection,
) -> Result<[u8; 16], ExportKeyingMaterialError> {
    let mut id = [0; 16];
    connection.export_keying_material(&mut id, ATTEMPT_EXPORTER_LABEL, b"")?;
    Ok(id)
}

const ATTEMPT_EXPORTER_LABEL: &[u8] = b"EXPORTER-miocube-member-fusion-attempt-1";

fn attempt_log(connection: &ControlConnection) -> AttemptLog {
    let role = AttemptRole::initial(connection);
    let mut log = match connection.diagnostic_dial() {
        Some((attempt, route)) => {
            let mut log = AttemptLog::with_local_id(attempt, role, "member_fusion");
            log.route_phase_id = Some(route);
            log
        }
        None => AttemptLog::new(role, "member_fusion"),
    }
    .with_round(1)
    .with_peer(connection.remote_id());
    log.incoming_attempt_id = connection.diagnostic_incoming_member_attempt();
    let mut attempt = [0; 16];
    if connection
        .export_keying_material(&mut attempt, ATTEMPT_EXPORTER_LABEL, b"")
        .is_ok()
    {
        log = log.with_shared(attempt);
    }
    log.original = Some(connection.stable_id());
    log
}

#[derive(Debug)]
struct Authorization {
    gate: AdmissionGate,
    resources: ResourceConfig,
    allow_custom: bool,
    member_relay: Option<crate::shared_member_relay::MemberRelay>,
    udp: Arc<crate::nat_connection::UdpPermission>,
    udp_config: MemberUdpConfig,
    tcp: Option<crate::tcp_punch::TcpPunch>,
    coordinator: Option<crate::connection_coordinator::CoordinatorHook>,
}

impl Authorization {
    async fn prepare_tcp_candidate(
        &self,
        original: &ControlHandle,
        exchange: &ControlExchange,
        bootstrap: bool,
        physical: iroh::endpoint::MemberPunching,
    ) -> io::Result<MemberDirectCandidate> {
        let tcp = self.tcp.as_ref().ok_or(io::ErrorKind::Unsupported)?;
        let mut log = AttemptLog::new(AttemptRole::initial(original), "member_fusion_tcp")
            .with_peer(original.remote_id());
        log.original = Some(original.stable_id());
        let mut candidate = tcp
            .prepare_fused(original, exchange, &self.gate, log, bootstrap, physical)
            .await?;
        let remote = candidate.route().clone();
        let validity = candidate.network_validity();
        let original = original.clone();
        let gate = self.gate.clone();
        Ok(MemberDirectCandidate::new(remote, move || {
            if bootstrap {
                candidate.retain_control(&original, &gate)
            } else {
                candidate.check(&original, &gate)?;
                candidate
                    .active
                    .take()
                    .expect("prepared fused TCP")
                    .retain();
                Ok(())
            }
        })
        .with_network_validity(validity))
    }
}

impl MemberFusionAdmission for Authorization {
    async fn authorize(&self, connection: &ControlConnection) -> io::Result<ControlConfirmation> {
        let log = attempt_log(connection);
        let admission = log.phase("member-admission", json!({"peer": connection.remote_id()}));
        if let Err(error) = self.gate.authenticate_fusion_member(connection).await {
            let result = if error.kind() == io::ErrorKind::PermissionDenied {
                "rejected"
            } else {
                "failed"
            };
            admission.finish_with(
                result,
                json!({"kind": format!("{:?}", error.kind()), "reason": error.to_string()}),
            );
            return Err(error);
        }
        admission.finish("succeeded");

        let gate = self.gate.clone();
        Ok(ControlConfirmation::with_control(move |connection| {
            Box::pin(async move {
                if !gate.allows(connection, ProtocolScope::Member) {
                    return Err(io::Error::new(
                        if connection.close_reason().is_some() {
                            io::ErrorKind::ConnectionAborted
                        } else {
                            io::ErrorKind::PermissionDenied
                        },
                        "member admission changed",
                    ));
                }
                let path = if connection
                    .paths()
                    .iter()
                    .any(|path| path.is_selected() && path.is_relay())
                {
                    "data-relay"
                } else {
                    "data-path"
                };
                log.event(path, "qualified", serde_json::Value::Null);
                Ok(())
            })
        }))
    }

    fn observe_path_validation(
        &self,
        connection: &ControlConnection,
    ) -> impl FnOnce(Result<Option<PathId>, &io::Error>) + Send + 'static {
        let phase =
            crate::connection_coordinator::connection_diagnostic::link_log_enabled().then(|| {
                attempt_log(connection).phase("member-path-validation", serde_json::Value::Null)
            });
        move |result| {
            let Some(phase) = phase else { return };
            match result {
                Ok(Some(path)) => {
                    phase.finish_with("succeeded", json!({"pathId": path.to_string()}))
                }
                Ok(None) => phase.finish("rejected"),
                Err(error) => phase.finish_with("failed", json!({"reason": error.to_string()})),
            }
        }
    }

    async fn prepare_member_data(
        &self,
        connection: &ControlConnection,
        allowed: &[u64],
    ) -> io::Result<Option<iroh::endpoint::AdmissionOutcome>> {
        let Some(coordinator) = self.coordinator.clone() else {
            return Ok(None);
        };
        if !crate::member_service::browser_bootstrap(connection, false).await? {
            return Ok(None);
        }
        let adapter = crate::connection_coordinator::NativeControlAdapter(coordinator);
        let prepared = Box::pin(crate::connection_coordinator::prepare_control_session(
            None,
            &connection.control_handle(),
            &adapter,
        ))
        .await?;
        prepared
            .into_outcome(
                connection,
                || allowed.to_vec(),
                |prepared| {
                    ControlConfirmation::with_control(move |control| {
                        Box::pin(async move {
                            prepared.confirm(&control.control_handle(), &adapter).await
                        })
                    })
                },
            )
            .await
            .map(Some)
    }

    fn is_current(&self, connection: &ControlConnection) -> bool {
        self.gate.allows(connection, ProtocolScope::Member)
    }

    fn path_retry_base(&self) -> Duration {
        Duration::from_millis(self.resources.maintenance.path_retry_base_ms)
    }

    fn udp_config(&self) -> Option<&MemberUdpConfig> {
        Some(&self.udp_config)
    }

    fn udp_scope(&self, connection: &Connection) -> Option<crate::nat_selector::LearningScope> {
        if !self.udp_config.enabled || !self.udp.enabled() {
            return None;
        }
        self.gate.member_learning_scope(connection)
    }

    fn udp_authorization_revision(
        &self,
        _connection: &Connection,
    ) -> Option<tokio::sync::watch::Receiver<u64>> {
        Some(self.udp.subscribe())
    }

    fn business_released(&self, connection: &Connection) {
        self.gate.publish_business(connection);
    }

    fn ip_data_enabled(&self) -> bool {
        !self.resources.udp_direct_disabled
    }

    fn permits_data_path(&self, remote: &iroh::TransportAddr) -> bool {
        match remote {
            iroh::TransportAddr::Relay(url) => {
                self.resources.allows(url.as_str(), ResourceUse::DataRelay)
            }
            iroh::TransportAddr::Ip(addr) => {
                self.ip_data_enabled() && self.resources.allows_direct_socket_addr(addr)
            }
            iroh::TransportAddr::Custom(addr) => match addr.id() {
                crate::tcp_transport::DATA_TRANSPORT_ID => self.resources.allows_custom(addr),
                crate::member_transport::DATA_TRANSPORT_ID => {
                    self.member_relay.as_ref().map_or_else(
                        || self.resources.allows_custom(addr),
                        |relay| relay.permits_address(addr),
                    )
                }
                id => self.allow_custom && !ResourceConfig::is_restricted_contact_carrier(id),
            },
            _ => false,
        }
    }

    fn custom_data_transports(&self) -> Vec<u64> {
        self.gate
            .allowed_data_carriers()
            .into_iter()
            .filter(|id| match *id {
                crate::tcp_transport::DATA_TRANSPORT_ID => !self.resources.tcp_direct_disabled,
                crate::member_transport::DATA_TRANSPORT_ID => {
                    self.member_relay.is_some() || self.resources.allows_member_data_relay()
                }
                id => self.allow_custom && !ResourceConfig::is_restricted_contact_carrier(id),
            })
            .collect()
    }

    fn member_direct(&self) -> Option<&dyn MemberDirectPaths> {
        (!self.resources.tcp_direct_disabled).then_some(self)
    }

    fn member_relay_transport(&self) -> Option<u64> {
        (self.member_relay.is_some() || self.resources.allows_member_data_relay())
            .then_some(crate::member_transport::DATA_TRANSPORT_ID)
    }

    fn shares_member_relay(
        &self,
        local: &iroh_base::CustomAddr,
        remote: &iroh_base::CustomAddr,
    ) -> bool {
        crate::member_transport::MemberDataTransport::shares_forwarder(local, remote)
    }

    fn permits_restricted_contact(&self, address: &iroh_base::CustomAddr) -> bool {
        self.resources.allows_member_contact_carrier(address)
    }

    fn selection_event(&self, connection: &ControlConnection, event: MemberFusionEvent) {
        let mut detail = serde_json::Value::Null;
        let result = match event {
            MemberFusionEvent::ReadySent => "ready-sent",
            MemberFusionEvent::ReadyReceived => "ready-received",
            MemberFusionEvent::QualificationRequested => "qualification-requested",
            MemberFusionEvent::QualificationConfirmed => "qualification-confirmed",
            MemberFusionEvent::QualificationUnavailable => "qualification-unavailable",
            MemberFusionEvent::Committed => "commit-sent",
            MemberFusionEvent::CommitReceived => "commit-received",
            MemberFusionEvent::Superseded => "superseded",
            MemberFusionEvent::OriginalReplaced { previous } => {
                detail = json!({"previousStableId": previous});
                "original-replaced"
            }
        };
        attempt_log(connection).event("member-fusion-admission-stage", result, detail);
    }
}

fn preferred_tcp_binding(
    bindings: &[std::net::SocketAddr],
    observers: &[iroh::RelayUrl],
) -> Option<std::net::SocketAddr> {
    let ipv4 = bindings.iter().copied().find(|addr| addr.is_ipv4());
    let ipv6 = bindings.iter().copied().find(|addr| addr.is_ipv6());
    let observers_ipv6_only = !observers.is_empty()
        && observers
            .iter()
            .all(|observer| matches!(observer.host(), Some(url::Host::Ipv6(_))));
    if observers_ipv6_only {
        ipv6.or(ipv4)
    } else {
        ipv4.or(ipv6)
    }
}

impl MemberDirectPaths for Authorization {
    fn transport_id(&self) -> u64 {
        crate::tcp_transport::DATA_TRANSPORT_ID
    }

    fn permits_candidate(&self, address: &iroh_base::CustomAddr) -> bool {
        self.resources.allows_custom(address)
            && crate::tcp_transport::TcpTransport::socket_addr(address)
                .is_ok_and(|addr| !addr.ip().is_unspecified())
    }

    fn candidate_socket_addr(
        &self,
        address: &iroh_base::CustomAddr,
    ) -> Option<std::net::SocketAddr> {
        crate::tcp_transport::TcpTransport::socket_addr(address).ok()
    }

    fn observers(&self) -> Vec<iroh::RelayUrl> {
        self.tcp
            .as_ref()
            .map_or_else(Vec::new, |tcp| tcp.observers.clone())
    }

    fn binding(&self) -> Option<std::net::SocketAddr> {
        let tcp = self.tcp.as_ref()?;
        let bindings = tcp.transport.bound_socket_addrs();
        preferred_tcp_binding(&bindings, &tcp.observers)
            .or_else(|| tcp.transport.bound_socket_addr())
    }

    fn bindings(&self) -> Vec<std::net::SocketAddr> {
        self.tcp
            .as_ref()
            .map_or_else(Vec::new, |tcp| tcp.transport.bound_socket_addrs())
    }

    fn traversal(&self) -> Option<(Duration, Duration)> {
        self.tcp
            .as_ref()
            .filter(|tcp| tcp.transport.supports_punching() && !tcp.observers.is_empty())
            .map(|_| {
                let policy = &self.resources.maintenance;
                (
                    Duration::from_millis(policy.contact_timeout_ms),
                    Duration::from_millis(policy.path_retry_base_ms),
                )
            })
    }

    fn prepare<'a>(
        &'a self,
        original: &'a ControlHandle,
        exchange: &'a ControlExchange,
        physical: iroh::endpoint::MemberPunching,
    ) -> futures_util::future::BoxFuture<'a, io::Result<MemberDirectCandidate>> {
        Box::pin(self.prepare_tcp_candidate(original, exchange, false, physical))
    }

    fn prepare_bootstrap<'a>(
        &'a self,
        original: &'a ControlHandle,
        exchange: &'a ControlExchange,
        physical: iroh::endpoint::MemberPunching,
    ) -> futures_util::future::BoxFuture<'a, io::Result<MemberDirectCandidate>> {
        Box::pin(self.prepare_tcp_candidate(original, exchange, true, physical))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

    #[tokio::test]
    async fn udp_permission_survives_redundant_writes_but_not_disable_and_restore() {
        let dir = tempfile::tempdir().unwrap();
        let node = NativeNetwork::create(&dir.path().join("node"))
            .await
            .unwrap();
        let udp = node.udp_connector();
        let permission = udp.fusion_permission(&node.gate);
        let old = permission.subscribe();
        udp.set_udp_enabled(true);
        assert!(!old.has_changed().unwrap());
        // No yield between the two transitions: a level-only check would pass.
        udp.set_udp_enabled(false);
        udp.set_udp_enabled(true);
        assert!(permission.enabled());
        assert!(old.has_changed().unwrap());
        let next = permission.subscribe();
        let local = *node.status().node_id.as_bytes();
        node.gate.update_authorization([local], []);
        assert!(!next.has_changed().unwrap());
        let other = *SecretKey::generate().public().as_bytes();
        node.gate.update_authorization([local, other], []);
        node.gate.update_authorization([local], []);
        assert!(next.has_changed().unwrap());
        assert!(!permission.subscribe().has_changed().unwrap());
        node.close().await;
    }

    #[test]
    fn preferred_tcp_binding_handles_dual_stack_and_ipv6_only_observers() {
        let v4 = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 4001));
        let v6 = SocketAddr::from((Ipv6Addr::UNSPECIFIED, 4002));
        let obs_v4: iroh::RelayUrl = "https://198.51.100.1:3478".parse().unwrap();
        let obs_v6: iroh::RelayUrl = "https://[2001:db8::1]:3478".parse().unwrap();
        let obs_domain: iroh::RelayUrl = "https://relay.example.com:3478".parse().unwrap();

        // Dual-stack with IPv6-only observers selects IPv6 binding directly.
        assert_eq!(
            preferred_tcp_binding(&[v4, v6], &[obs_v6.clone()]),
            Some(v6)
        );
        // Dual-stack with mixed or domain observers starts with IPv4 (and repair falls back to IPv6).
        assert_eq!(
            preferred_tcp_binding(&[v4, v6], &[obs_v4, obs_v6.clone()]),
            Some(v4)
        );
        assert_eq!(preferred_tcp_binding(&[v4, v6], &[obs_domain]), Some(v4));
        // IPv6-only listener always returns IPv6.
        assert_eq!(preferred_tcp_binding(&[v6], &[]), Some(v6));
        assert_eq!(preferred_tcp_binding(&[], &[obs_v6]), None);
    }

    #[tokio::test]
    async fn bind_member_fusion_endpoint_respects_replacement_ready_quarantine() {
        let dir = tempfile::tempdir().unwrap();
        let node_dir = dir.path().join("node");
        let mut node = NativeNetwork::create(&node_dir).await.unwrap();
        node.replacement_ready = false;

        let endpoint = node
            .bind_member_fusion_endpoint(Duration::from_secs(5))
            .await
            .unwrap();
        let remote = iroh::EndpointAddr::new(SecretKey::generate().public());
        assert!(matches!(
            node.gate.before_connect(&remote, FUSED_MEMBER_ALPN),
            iroh::endpoint::BeforeConnectOutcome::Reject
        ));
        endpoint.close().await;
    }
}

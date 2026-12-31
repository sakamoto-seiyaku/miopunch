//! Local member session snapshots and the diagnostic receipt for a product Ping.

use std::{
    error::Error,
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use futures_util::StreamExt;
use iroh::{
    EndpointAddr, EndpointId, TransportAddr,
    endpoint::{
        ConnectionError, LocalTransportAddr, MemberAcquisition, MemberConnection, Path, PathEvent,
        PathEventStream, PathStats,
    },
};
use p2panda_core::VerifyingKey;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::{
    connection_coordinator::connection_diagnostic::{
        close_reason, emit_link, link_log_enabled, next_ping_id,
    },
    management_auth::NetworkAnchor,
    native_client::{ClientError, NativeClient},
    native_member_services::{MemberService, ServiceContact},
    native_network::member_fusion_attempt_id,
    path_selection::MemberPathKind,
    resources::ResourceEndpoint,
};

/// Read-only snapshot of this client's current network.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MemberLinks {
    pub network: NetworkAnchor,
    pub peers: Vec<MemberLink>,
    pub member_data_relay_enabled: bool,
    pub member_data_relay_available: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MemberLink {
    pub peer: EndpointId,
    pub display_name: Option<String>,
    pub session: Option<MemberLinkSession>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MemberLinkSession {
    pub id: Option<String>,
    pub paths: Vec<MemberLinkPath>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberLinkPath {
    pub id: String,
    pub kind: MemberPathKind,
    pub selected: bool,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_address_scope"
    )]
    pub address_scope: Option<iroh::AddressScope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_via: Option<EndpointId>,
    #[serde(flatten)]
    pub quality: MemberPathQuality,
}

fn serialize_address_scope<S>(
    scope: &Option<iroh::AddressScope>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match scope {
        Some(scope) => serializer.serialize_str(scope.as_str()),
        None => serializer.serialize_none(),
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberPathQuality {
    /// ACK-derived RTT for this path. No sample means unknown, even if a
    /// recent product Ping to the same member succeeded.
    pub rtt_us: Option<u64>,
    /// Cumulative QUIC packet loss on this path.
    pub lost_packets: Option<u64>,
}

impl From<PathStats> for MemberPathQuality {
    fn from(stats: PathStats) -> Self {
        observed_stats(stats, false).0
    }
}

/// Where the Ping reached, including phases before the request was sent.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MemberPingStage {
    Ready,
    Connect,
    OpenStream,
    Send,
    Response,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MemberPingFailure {
    pub stage: MemberPingStage,
    pub reason: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MemberPing {
    pub request_id: usize,
    pub network: NetworkAnchor,
    pub session_id: Option<String>,
    pub acquisition: Option<MemberAcquisition>,
    pub total_time: Duration,
    /// Time from sending PING to receiving PONG on the product stream, not path RTT.
    pub response_time: Option<Duration>,
    pub failure: Option<MemberPingFailure>,
}

impl NativeClient {
    /// Save the native provider and consumer setting and apply it immediately.
    pub async fn set_member_data_relay_enabled(&self, enabled: bool) -> Result<(), ClientError> {
        let runtime = self.runtime();
        runtime.require_ready()?;
        let node = runtime.node.lock().await;
        let relay = runtime
            .resources
            .member_relay
            .as_ref()
            .expect("native member relay");
        if enabled && !relay.resource_allowed() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "member data relay is disabled by resources",
            )
            .into());
        }
        let mut config = node.resource_configuration()?;
        config.member_data_relay_disabled = !enabled;
        node.save_resource_configuration(&config)?;
        relay.set_enabled(enabled);
        Ok(())
    }

    /// Read the saved router port-mapping protocol switches.
    pub async fn port_mapping(&self) -> Result<crate::resources::PortMapping, ClientError> {
        let runtime = self.runtime();
        let node = runtime.node.lock().await;
        Ok(node.resource_configuration()?.port_mapping)
    }

    /// Read the saved router port-mapping switches together with live UDP and
    /// TCP lease status.
    pub async fn port_mapping_status(
        &self,
    ) -> Result<crate::resources::PortMappingRuntimeStatus, ClientError> {
        let runtime = self.runtime();
        let node = runtime.node.lock().await;
        let config = node.resource_configuration()?.port_mapping;
        Ok(runtime.resources.port_mapping_status(config))
    }

    /// Save updated router port-mapping protocol switches and apply them
    /// immediately to both live UDP and TCP transports without restarting.
    pub async fn set_port_mapping(
        &self,
        upnp: Option<bool>,
        pcp: Option<bool>,
        nat_pmp: Option<bool>,
    ) -> Result<crate::resources::PortMappingRuntimeStatus, ClientError> {
        self.apply_port_mapping_update(upnp, pcp, nat_pmp, false)
            .await
    }

    /// Save updated router port-mapping protocol switches, apply them to live
    /// UDP and TCP transports, and wait for both portmapper actors to process
    /// the update.
    pub async fn set_port_mapping_and_wait(
        &self,
        upnp: Option<bool>,
        pcp: Option<bool>,
        nat_pmp: Option<bool>,
    ) -> Result<crate::resources::PortMappingRuntimeStatus, ClientError> {
        self.apply_port_mapping_update(upnp, pcp, nat_pmp, true)
            .await
    }

    async fn apply_port_mapping_update(
        &self,
        upnp: Option<bool>,
        pcp: Option<bool>,
        nat_pmp: Option<bool>,
        wait: bool,
    ) -> Result<crate::resources::PortMappingRuntimeStatus, ClientError> {
        if upnp.is_none() && pcp.is_none() && nat_pmp.is_none() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "specify at least one port mapping protocol (upnp, pcp, nat_pmp)",
            )
            .into());
        }
        let runtime = self.runtime();
        runtime.require_active()?;
        let updated = {
            let node = runtime.node.lock().await;
            let mut config = node.resource_configuration()?;
            if let Some(value) = upnp {
                config.port_mapping.upnp = value;
            }
            if let Some(value) = pcp {
                config.port_mapping.pcp = value;
            }
            if let Some(value) = nat_pmp {
                config.port_mapping.nat_pmp = value;
            }
            node.save_resource_configuration(&config)?;
            config.port_mapping
        };
        if wait {
            runtime.resources.set_port_mapping_and_wait(updated).await;
        } else {
            runtime.resources.set_port_mapping(updated);
        }
        Ok(runtime.resources.port_mapping_status(updated))
    }

    /// Read the current admitted peers and the owner's existing sessions.
    pub async fn member_links(&self) -> MemberLinks {
        let runtime = self.runtime();
        let node = runtime.node.lock().await;
        let (owner, gate) = runtime
            .resources
            .member_fusion
            .as_ref()
            .expect("native client member owner");
        let classify = runtime.resources.member_path_classifier();
        let interfaces = runtime.resources.endpoint().interfaces_state();
        let relay = runtime
            .resources
            .member_relay
            .as_ref()
            .expect("native member relay");
        let peers = gate
            .member_contact_peers()
            .into_iter()
            .map(|peer| {
                let display_name = VerifyingKey::from_bytes(peer.as_bytes())
                    .ok()
                    .and_then(|id| node.device_naming.names.name(id))
                    .map(str::to_owned);
                let session = owner
                    .selected_connection(peer)
                    .map(|connection| MemberLinkSession {
                        id: session_id(&connection),
                        paths: data_paths(&connection, &classify, Some(&interfaces), None),
                    });
                MemberLink {
                    peer,
                    display_name,
                    session,
                }
            })
            .collect();
        MemberLinks {
            network: node.anchor,
            peers,
            member_data_relay_enabled: relay.transport.enabled(),
            member_data_relay_available: relay.resource_allowed(),
        }
    }

    /// Own a manual session at the host; an IPC waiter is not a Ping round.
    pub async fn ping_member_rounds(
        &self,
        peer: EndpointId,
        cancel: &tokio_util::sync::CancellationToken,
        publish: impl FnMut(MemberPing),
    ) {
        crate::maintenance_policy::run_ping_rounds(cancel, || self.ping_member(peer), publish)
            .await;
    }

    /// Send the normal business Ping to a member and report the observed phases.
    pub async fn ping_member(&self, peer: EndpointId) -> MemberPing {
        let runtime = self.runtime();
        let mut trace = PingTrace::new(peer);
        let network = runtime.node.lock().await.anchor;
        let result = async {
            runtime.require_ready()?;
            trace.begin(MemberPingStage::Connect);
            let deadline = Instant::now() + crate::connection_budget::DEFAULT;
            let connection = runtime
                .resources
                .connect_member_observed(EndpointAddr::new(peer), deadline, &mut |acquisition| {
                    trace.acquired(acquisition)
                })
                .await?;
            trace.session_id = session_id(&connection);
            exchange_ping(&ServiceContact::Member(connection), |stage| {
                trace.begin(stage)
            })
            .await
        }
        .await;
        trace.finish(network, result)
    }

    /// Force an immediate direct-path re-discovery & UDP/TCP hole-punch round
    /// for `peer`, clearing per-peer contact backoff and returning the updated
    /// ping receipt alongside the post-reprobe session route & RTT observation.
    pub async fn reprobe_member_direct(
        &self,
        peer: EndpointId,
    ) -> Result<(MemberPing, Option<MemberLinkSession>), ClientError> {
        const DIRECT_UDP_BUDGET: Duration = Duration::from_secs(3);
        const DIRECT_REPAIR_BUDGET: Duration = Duration::from_secs(3);

        let runtime = self.runtime();
        runtime.require_ready()?;
        let network = runtime.node.lock().await.anchor;
        let (owner, _gate) = runtime
            .resources
            .member_fusion
            .as_ref()
            .ok_or("member transport unavailable")?;

        // 1. Clear every per-peer contact cooldown / punch backoff before reprobing.
        for class in [
            crate::resources::ContactClass::Foreground,
            crate::resources::ContactClass::Recovery,
            crate::resources::ContactClass::Background,
            crate::resources::ContactClass::Standby,
        ] {
            runtime.resources.reset_contact(peer, class);
        }

        // 2. Gather any known endpoint hints from live or saved member state,
        //    re-feed them into the connection, and acquire/reuse the member session.
        let mut target_addr = EndpointAddr::new(peer);
        if let Some(existing) = owner.selected_connection(peer) {
            for info in existing.paths().iter() {
                target_addr.addrs.insert(info.remote_addr().clone());
            }
        }
        let mut trace = PingTrace::new(peer);
        trace.begin(MemberPingStage::Connect);
        if !target_addr.addrs.is_empty() {
            owner.learn_path_candidates(target_addr.clone()).await;
        }
        let connect_deadline = Instant::now() + crate::connection_budget::DEFAULT;
        let connection = runtime
            .resources
            .connect_member_observed(
                target_addr,
                connect_deadline,
                &mut |acquisition| trace.acquired(acquisition),
            )
            .await?;
        trace.session_id = session_id(&connection);

        // 3. Trigger an immediate bounded direct-path punch & repair round when
        //    no qualified direct path is currently active.
        let direct_before = connection.has_qualified_direct();
        let mut udp_attempted = false;
        let mut repair_attempted = false;
        if !direct_before {
            connection.reset_punch_cooldown();
            let cancel = tokio_util::sync::CancellationToken::new();
            udp_attempted = true;
            let udp_deadline = Instant::now() + DIRECT_UDP_BUDGET;
            let _ = connection
                .coordinate_udp_traversal(udp_deadline, &cancel)
                .await;
            if !connection.has_qualified_direct() {
                repair_attempted = true;
                let repair_deadline = Instant::now() + DIRECT_REPAIR_BUDGET;
                let _ = connection
                    .repair_path_until(repair_deadline, cancel.clone())
                    .await;
            }
        }
        let direct_after = connection.has_qualified_direct();

        // 4. Observe post-reprobe reachability & RTT via business Ping and capture
        //    the latest route snapshot from the live member session.
        let ping_result = exchange_ping(&ServiceContact::Member(connection.clone()), |stage| {
            trace.begin(stage)
        })
        .await;
        let ping = trace.finish(network, ping_result);

        let classify = runtime.resources.member_path_classifier();
        let interfaces = runtime.resources.endpoint().interfaces_state();
        let observed_conn = owner.selected_connection(peer).unwrap_or(connection);
        let session = Some(MemberLinkSession {
            id: session_id(&observed_conn),
            paths: data_paths(&observed_conn, &classify, Some(&interfaces), None),
        });

        if link_log_enabled() {
            emit_link(json!({
                "event": "member-direct-reprobe",
                "peer": peer.to_string(),
                "direct_before": direct_before,
                "direct_after": direct_after,
                "udp_attempted": udp_attempted,
                "repair_attempted": repair_attempted,
                "response_ms": ping.response_time.map(|d| d.as_secs_f64() * 1000.0),
                "paths": session.as_ref().map(|s| &s.paths),
            }));
        }

        Ok((ping, session))
    }
}

pub(crate) async fn exchange_ping(
    contact: &ServiceContact,
    mut begin: impl FnMut(MemberPingStage) + Send,
) -> Result<(Instant, Instant), ClientError> {
    tokio::time::timeout(Duration::from_secs(5), async {
        begin(MemberPingStage::OpenStream);
        let transport = contact.open(MemberService::Ping).await?;
        let (mut send, mut recv) = transport.stream_halves(true).await?;
        begin(MemberPingStage::Send);
        send.write_all(b"PING").await?;
        send.finish()?;
        let sent = Instant::now();
        begin(MemberPingStage::Response);
        if recv.read_to_end(64).await? != b"PONG" {
            return Err("unexpected member response".into());
        }
        Ok((sent, Instant::now()))
    })
    .await?
}

struct PingTrace {
    request: usize,
    peer: EndpointId,
    started: Instant,
    current: Option<(MemberPingStage, Instant)>,
    acquisition: Option<MemberAcquisition>,
    session_id: Option<String>,
    enabled: bool,
}

impl PingTrace {
    fn new(peer: EndpointId) -> Self {
        let mut trace = Self {
            request: next_ping_id(),
            peer,
            started: Instant::now(),
            current: None,
            acquisition: None,
            session_id: None,
            enabled: link_log_enabled(),
        };
        trace.begin(MemberPingStage::Ready);
        trace
    }

    fn begin(&mut self, stage: MemberPingStage) {
        self.end("succeeded", None);
        self.current = Some((stage, Instant::now()));
        self.emit(stage, "started", Duration::ZERO, None);
    }

    fn acquired(&mut self, acquisition: MemberAcquisition) {
        self.acquisition = Some(acquisition);
        self.emit(
            MemberPingStage::Connect,
            "acquisition",
            self.started.elapsed(),
            None,
        );
    }

    fn emit(&self, stage: MemberPingStage, result: &str, duration: Duration, reason: Option<&str>) {
        if !self.enabled {
            return;
        }
        let (acquisition, local_attempt, incoming_attempt) = match self.acquisition {
            Some(MemberAcquisition::Reused) => (Some("reused"), None, None),
            Some(MemberAcquisition::Joined {
                local_attempt_id,
                incoming_attempt_id,
            }) => (Some("joined"), local_attempt_id, incoming_attempt_id),
            Some(MemberAcquisition::Started { local_attempt_id }) => {
                (Some("started"), local_attempt_id, None)
            }
            None => (None, None, None),
        };
        emit_link(json!({
            "event": "member-ping", "requestId": self.request, "peer": self.peer,
            "sessionId": self.session_id, "phase": stage, "result": result,
            "durationMs": duration.as_millis() as u64, "elapsedMs": self.started.elapsed().as_millis() as u64,
            "acquisition": acquisition, "localAttemptId": local_attempt,
            "incomingAttemptId": incoming_attempt, "reason": reason,
        }));
    }

    fn end(&mut self, result: &str, reason: Option<&str>) {
        if let Some((stage, started)) = self.current.take() {
            self.emit(stage, result, started.elapsed(), reason);
        }
    }

    fn finish(
        mut self,
        network: NetworkAnchor,
        result: Result<(Instant, Instant), ClientError>,
    ) -> MemberPing {
        let total_time = self.started.elapsed();
        let mut response_time = None;
        let mut failure = None;
        match result {
            Ok((sent, received)) => {
                response_time = Some(received - sent);
                self.end("succeeded", None);
            }
            Err(error) => {
                let stage = self.current.expect("Ping phase").0;
                let reason = ping_error(error.as_ref());
                self.end("failed", Some(&reason));
                failure = Some(MemberPingFailure { stage, reason });
            }
        }
        MemberPing {
            request_id: self.request,
            network,
            session_id: self.session_id.take(),
            acquisition: self.acquisition,
            total_time,
            response_time,
            failure,
        }
    }
}

impl Drop for PingTrace {
    fn drop(&mut self) {
        self.end("cancelled", None);
    }
}

fn ping_error(error: &(dyn Error + 'static)) -> String {
    let mut cause = Some(error);
    while let Some(source) = cause {
        if let Some(closed) = source.downcast_ref::<ConnectionError>() {
            return link_close_error(closed);
        }
        cause = source.source();
    }
    error.to_string()
}

fn link_close_error(error: &ConnectionError) -> String {
    // Record the transport code while omitting peer-supplied close text.
    match error {
        ConnectionError::ApplicationClosed(close) => {
            format!("Peer application closed (code {})", close.error_code)
        }
        ConnectionError::ConnectionClosed(close) => {
            format!("Peer QUIC close (code {})", close.error_code)
        }
        _ => error.to_string(),
    }
}

fn session_id(connection: &MemberConnection) -> Option<String> {
    member_fusion_attempt_id(connection).ok().map(hex::encode)
}

fn data_paths(
    connection: &MemberConnection,
    classify: &impl Fn(&TransportAddr) -> Option<MemberPathKind>,
    interfaces: Option<&iroh::address_scope::InterfaceState>,
    mut details: Option<&mut Vec<Value>>,
) -> Vec<MemberLinkPath> {
    connection
        .paths()
        .iter()
        .filter_map(|path| {
            let remote = path.remote_addr();
            let kind = classify(remote)?;
            let address = observe_transport(remote, path.local_addr(), interfaces);
            let (quality, stats) = observed_stats(path.stats(), details.is_some());
            let link = MemberLinkPath {
                id: path.id().to_string(),
                kind,
                selected: path.is_selected(),
                address_scope: address.and_then(|(_, scope)| scope),
                relay_via: match remote {
                    TransportAddr::Custom(address) => {
                        crate::shared_member_relay::relay_via(address)
                    }
                    _ => None,
                },
                quality,
            };
            if let (Some(details), Some(stats)) = (&mut details, stats) {
                details.push(path_detail(
                    &link.id,
                    kind,
                    link.selected,
                    &transport_detail(remote, address),
                    stats,
                ));
            }
            Some(link)
        })
        .collect()
}

pub(crate) fn session_events(connection: &MemberConnection) -> Option<PathEventStream> {
    link_log_enabled().then(|| connection.path_events())
}

pub(crate) async fn observe_session(
    connection: &MemberConnection,
    resources: &ResourceEndpoint,
    events: Option<PathEventStream>,
) {
    let Some(mut events) = events else { return };
    let classify = resources.member_path_classifier();
    let id = session_id(connection);
    let peer = connection.remote_id();
    let started = Instant::now();
    let report = |event: &str, result: &str, detail: Value| {
        emit_link(json!({
            "event": event, "result": result, "peer": peer, "sessionId": id,
            "stableId": connection.stable_id(), "elapsedMs": started.elapsed().as_millis() as u64,
            "detail": detail,
        }));
    };
    let interfaces = resources.endpoint().interfaces_state();
    let mut path_details = Vec::new();
    let paths = data_paths(
        connection,
        &classify,
        Some(&interfaces),
        Some(&mut path_details),
    );
    let mut selected = paths
        .iter()
        .find(|path| path.selected)
        .map(|path| path.id.clone());
    report(
        "member-session",
        "established",
        json!({
            "initialPathKind": classify(connection.initial_data_path()),
            // The handoff retains only a remote address, not a path ID.
            "initialPathTransport": path_transport_detail(connection.initial_data_path(), Some(&interfaces)),
            "paths": paths,
            "pathDetails": path_details,
        }),
    );

    while let Some(event) = events.next().await {
        let interfaces = resources.endpoint().interfaces_state();
        match event {
            PathEvent::Opened {
                id,
                remote_addr,
                local_addr,
                ..
            } => {
                if let Some(kind) = classify(&remote_addr) {
                    let stats = connection.paths().get(id).map(|path| path.stats());
                    report_path(
                        &report,
                        "opened",
                        id.to_string(),
                        kind,
                        bound_transport_detail(&remote_addr, &local_addr, &interfaces),
                        stats,
                    );
                }
            }
            PathEvent::Closed {
                id,
                remote_addr,
                local_addr,
                last_stats,
                ..
            } => {
                if let Some(kind) = classify(&remote_addr) {
                    let path = id.to_string();
                    report_path(
                        &report,
                        "closed",
                        path.clone(),
                        kind,
                        bound_transport_detail(&remote_addr, &local_addr, &interfaces),
                        Some(*last_stats),
                    );
                    if selected.as_ref() == Some(&path) {
                        report(
                            "member-path",
                            "selection-cleared",
                            json!({"fromPathId": selected.take()}),
                        );
                    }
                }
            }
            PathEvent::Selected {
                id,
                remote_addr,
                local_addr,
                ..
            } => {
                if let Some(kind) = classify(&remote_addr) {
                    let paths = connection.paths();
                    let (quality, stats) = paths
                        .get(id)
                        .map(|path| observed_stats(path.stats(), true))
                        .unzip();
                    let transport = bound_transport_detail(&remote_addr, &local_addr, &interfaces);
                    let path = id.to_string();
                    report(
                        "member-path",
                        "selected",
                        json!({
                            "fromPathId": selected.replace(path.clone()),
                            "pathId": path,
                            "kind": kind,
                            "addressScope": transport["addressScope"],
                            "transport": transport,
                            "quality": quality,
                            "stats": stats,
                        }),
                    );
                }
            }
            PathEvent::SelectionCleared => {
                if selected.is_some() {
                    report(
                        "member-path",
                        "selection-cleared",
                        json!({"fromPathId": selected.take()}),
                    );
                }
            }
            PathEvent::Lagged { missed, .. } => {
                let paths = data_paths(connection, &classify, Some(&interfaces), None);
                selected = paths
                    .iter()
                    .find(|path| path.selected)
                    .map(|path| path.id.clone());
                report(
                    "member-path",
                    "events-missed",
                    json!({"missed": missed, "paths": paths}),
                );
            }
            _ => {}
        }
    }
    let closed = connection.closed().await;
    report(
        "member-session",
        "closed",
        json!({"reason": close_reason(Some(&closed)), "error": link_close_error(&closed)}),
    );
}

fn report_path(
    report: &impl Fn(&str, &str, Value),
    result: &str,
    id: String,
    kind: MemberPathKind,
    transport: Value,
    stats: Option<PathStats>,
) {
    let (quality, stats) = stats.map(|stats| observed_stats(stats, true)).unzip();
    report(
        "member-path",
        result,
        json!({
            "pathId": id,
            "kind": kind,
            "addressScope": transport["addressScope"],
            "transport": transport,
            "quality": quality,
            "stats": stats,
        }),
    );
}

fn ip_family(ip: IpAddr) -> &'static str {
    match ip {
        IpAddr::V4(_) => "ipv4",
        IpAddr::V6(_) => "ipv6",
    }
}

pub(crate) fn path_local_ip(local: &LocalTransportAddr) -> Option<IpAddr> {
    match local {
        LocalTransportAddr::Ip(ip) => *ip,
        LocalTransportAddr::Custom(Some(addr)) => {
            crate::path_selection::tcp_socket(addr).map(|socket| socket.ip())
        }
        _ => None,
    }
}

pub(crate) fn observe_transport(
    address: &TransportAddr,
    local: &LocalTransportAddr,
    interfaces: Option<&iroh::address_scope::InterfaceState>,
) -> Option<(SocketAddr, Option<iroh::AddressScope>)> {
    Path::observe_bound_address(
        address,
        path_local_ip(local),
        interfaces,
        crate::path_selection::tcp_socket,
    )
}

fn diagnostic_ip_scope_label(ip: IpAddr, scope: Option<iroh::AddressScope>) -> &'static str {
    if let Some(scope) = scope {
        return scope.as_str();
    }
    match ip.to_canonical() {
        IpAddr::V4(v4) if v4.is_loopback() => "loopback",
        IpAddr::V4(v4) if v4.is_link_local() => "link-local",
        IpAddr::V6(v6) if v6.is_loopback() => "loopback",
        IpAddr::V6(v6) if v6.is_unicast_link_local() => "link-local",
        _ => "non-advertisable",
    }
}

pub(crate) fn bound_transport_detail(
    address: &TransportAddr,
    local: &LocalTransportAddr,
    interfaces: &iroh::address_scope::InterfaceState,
) -> Value {
    transport_detail(address, observe_transport(address, local, Some(interfaces)))
}

fn path_transport_detail(
    address: &TransportAddr,
    interfaces: Option<&iroh::address_scope::InterfaceState>,
) -> Value {
    transport_detail(
        address,
        Path::observe_address(address, interfaces, crate::path_selection::tcp_socket),
    )
}

fn transport_detail(
    address: &TransportAddr,
    observed: Option<(SocketAddr, Option<iroh::AddressScope>)>,
) -> Value {
    if let Some((socket, scope)) = observed {
        let transport = if matches!(address, TransportAddr::Ip(_)) {
            "udp"
        } else {
            "tcp"
        };
        return json!({
            "transport": transport,
            "ipFamily": ip_family(socket.ip()),
            "addressScope": scope.map(iroh::AddressScope::as_str),
            "ipScope": diagnostic_ip_scope_label(socket.ip(), scope),
            "port": socket.port(),
        });
    }
    match address {
        TransportAddr::Relay(_) => json!({
            "transport": "iroh-relay",
        }),
        TransportAddr::Custom(addr) => {
            if addr.id() == crate::tcp_transport::DATA_TRANSPORT_ID {
                return json!({ "transport": "tcp" });
            }
            if addr.id() == crate::member_transport::DATA_TRANSPORT_ID {
                return json!({
                    "transport": "member-relay",
                    "relayVia": crate::shared_member_relay::relay_via(addr),
                });
            }
            #[cfg(feature = "rtc-probe")]
            if addr.id() == crate::rtc_transport::TRANSPORT_ID {
                return json!({ "transport": "rtc" });
            }
            json!({
                "transport": "custom",
                "transportId": addr.id(),
            })
        }
        _ => json!({ "transport": "other" }),
    }
}

fn observed_stats(stats: PathStats, include_detail: bool) -> (MemberPathQuality, Option<Value>) {
    let sample = Path::sample_stats(&stats);
    let quality = MemberPathQuality {
        rtt_us: sample.measured_rtt.map(|rtt| rtt.as_micros() as u64),
        lost_packets: sample.measured_lost_packets,
    };
    let detail = include_detail.then(|| {
        json!({
            "rttUs": quality.rtt_us,
            "minRttUs": sample.min_rtt.map(|rtt| rtt.as_micros() as u64),
            "lostPackets": quality.lost_packets,
            "txDatagrams": sample.tx_datagrams,
            "rxDatagrams": sample.rx_datagrams,
            "cwndBytes": sample.cwnd_bytes,
            "congestionEvents": sample.raw_congestion_events,
            "spuriousCongestionEvents": sample.spurious_congestion_events,
            "currentConsecutivePto": sample.pto_count,
            "currentMtu": sample.current_mtu,
        })
    });
    (quality, detail)
}

pub(crate) fn path_detail(
    id: &str,
    kind: MemberPathKind,
    selected: bool,
    transport: &Value,
    stats: Value,
) -> Value {
    json!({
        "pathId": id,
        "kind": kind,
        "selected": selected,
        "addressScope": transport["addressScope"],
        "transport": transport,
        "stats": stats,
    })
}

pub(crate) fn path_stats_detail(stats: PathStats) -> Value {
    observed_stats(stats, true).1.expect("detail requested")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

    #[tokio::test]
    async fn relay_choice_handoff_persists_only_the_latest_local_choice() {
        use crate::{
            member_relay_provider::MemberRelayProvider, native_network::NativeNetwork,
            network_migration::copy_member_relay_choice, resources::ResourceUse,
        };

        let dir = tempfile::tempdir().unwrap();
        let source = NativeNetwork::create(dir.path().join("source"))
            .await
            .unwrap();
        let target_path = dir.path().join("target");
        let target = NativeNetwork::create(&target_path).await.unwrap();
        let mut prepared = target.resource_configuration().unwrap();
        prepared.replacement = Some(Vec::new());
        target.save_resource_configuration(&prepared).unwrap();

        let mut active = source.resource_configuration().unwrap();
        active.member_data_relay_disabled = true;
        source.save_resource_configuration(&active).unwrap();
        copy_member_relay_choice(&source, &target).unwrap();
        target.close().await;

        let target = NativeNetwork::open(&target_path).await.unwrap();
        let saved = target.resource_configuration().unwrap();
        let mut expected = prepared.clone();
        expected.member_data_relay_disabled = true;
        assert_eq!(saved, expected);
        let relay = MemberRelayProvider::new(target.admission_gate().clone(), &saved);
        assert!(relay.resource_allowed());
        assert!(!relay.transport.enabled());

        prepared.disabled_uses.insert(ResourceUse::DataRelay);
        target.save_resource_configuration(&prepared).unwrap();
        active.member_data_relay_disabled = false;
        source.save_resource_configuration(&active).unwrap();
        copy_member_relay_choice(&source, &target).unwrap();
        let saved = target.resource_configuration().unwrap();
        assert_eq!(saved, prepared);
        // The target still disallows DataRelay; the saved local choice alone
        // cannot turn it back on.
        let relay = MemberRelayProvider::new(target.admission_gate().clone(), &saved);
        assert!(!relay.resource_allowed());
        assert!(!relay.transport.enabled());
        tokio::join!(target.close(), source.close());
    }

    #[test]
    fn path_transport_detail_emits_unified_three_tier_address_scope() {
        let lan = TransportAddr::Ip(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)),
            4433,
        ));
        let ula = TransportAddr::Ip(SocketAddr::new(
            IpAddr::V6("fd00:1::20".parse::<Ipv6Addr>().unwrap()),
            4433,
        ));
        let public = TransportAddr::Ip(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(93, 184, 216, 20)),
            4433,
        ));
        let overlay = TransportAddr::Ip(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(100, 64, 0, 20)),
            4433,
        ));

        let unbound = |address| path_transport_detail(address, None);
        assert_eq!(unbound(&lan)["addressScope"], "private-lan");
        assert_eq!(unbound(&lan)["ipScope"], "private-lan");
        assert_eq!(unbound(&ula)["addressScope"], "private-lan");
        assert_eq!(unbound(&public)["addressScope"], "public");
        assert_eq!(unbound(&overlay)["addressScope"], "overlay");
        assert_eq!(unbound(&overlay)["ipScope"], "overlay");
    }

    #[test]
    fn udp_and_tcp_details_follow_the_binding_even_after_close() {
        use miocube_core::transport_ids::tcp_address;
        use netwatch::interfaces::{
            Interface, InterfaceKind, InterfaceSpec, IpNet, Ipv4Net, State,
        };

        let iface = |name: &str, kind, ip, prefix| {
            Interface::from_spec(InterfaceSpec {
                name: name.into(),
                is_up: true,
                addrs: vec![IpNet::V4(Ipv4Net::new(ip, prefix).unwrap())],
                kind,
                ..Default::default()
            })
        };
        let eth = Ipv4Addr::new(10, 1, 1, 2);
        let wg = Ipv4Addr::new(10, 8, 0, 1);
        let interfaces = State::from_interfaces(
            vec![
                iface("eth0", InterfaceKind::Regular, eth, 24),
                iface("wg0", InterfaceKind::Tunnel, wg, 8),
            ],
            None,
        );
        let peer = "10.1.1.3:4433".parse().unwrap();
        let udp = TransportAddr::Ip(peer);
        let tcp = TransportAddr::Custom(tcp_address(peer));
        for remote in [&udp, &tcp] {
            let hint = path_transport_detail(remote, Some(&interfaces));
            assert_eq!(hint["addressScope"], "overlay");
            assert_eq!(hint["ipScope"], "overlay");
        }
        for (ip, expected) in [(eth, "private-lan"), (wg, "overlay")] {
            let local_udp = LocalTransportAddr::Ip(Some(ip.into()));
            let local_tcp = LocalTransportAddr::Custom(Some(tcp_address((ip, 5000).into())));
            for (remote, local, kind) in [(&udp, local_udp, "udp"), (&tcp, local_tcp, "tcp")] {
                let detail = bound_transport_detail(remote, &local, &interfaces);
                assert_eq!(detail["transport"], kind);
                assert_eq!(detail["addressScope"], expected);
                assert_eq!(detail["ipScope"], expected);
            }
        }
    }
}

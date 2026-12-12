//! Local member session snapshots and the diagnostic receipt for a product Ping.

use std::{error::Error, net::IpAddr, time::Duration};

use futures_util::StreamExt;
use iroh::{
    EndpointAddr, EndpointId, TransportAddr,
    endpoint::{
        ConnectionError, MemberAcquisition, MemberConnection, Path, PathEvent, PathEventStream,
        PathStats,
    },
};
use p2panda_core::VerifyingKey;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::{
    connection_coordinator::connection_diagnostic::{
        close_reason, emit_link, link_log_enabled, next_id,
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
    /// RTT is measured after the path has an ACK sample.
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
            request: next_id(),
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
            let (quality, stats) = observed_stats(path.stats(), details.is_some());
            let link = MemberLinkPath {
                id: path.id().to_string(),
                kind,
                selected: path.is_selected(),
                address_scope: transport_address_scope(remote, interfaces),
                relay_via: match remote {
                    TransportAddr::Custom(address) => {
                        crate::shared_member_relay::relay_via(address)
                    }
                    _ => None,
                },
                quality,
            };
            if let Some(details) = &mut details {
                details.push(json!({
                    "pathId": link.id,
                    "kind": kind,
                    "selected": link.selected,
                    "addressScope": link.address_scope.map(iroh::AddressScope::as_str),
                    "transport": path_transport_detail_with_interfaces(remote, interfaces),
                    "stats": stats,
                }));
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
            "initialPathTransport": path_transport_detail_with_interfaces(
                connection.initial_data_path(),
                Some(&interfaces),
            ),
            "paths": paths,
            "pathDetails": path_details,
        }),
    );

    while let Some(event) = events.next().await {
        let interfaces = resources.endpoint().interfaces_state();
        match event {
            PathEvent::Opened {
                id, remote_addr, ..
            } => {
                if let Some(kind) = classify(&remote_addr) {
                    let stats = connection.paths().get(id).map(|path| path.stats());
                    report_path(
                        &report,
                        "opened",
                        id.to_string(),
                        kind,
                        &remote_addr,
                        Some(&interfaces),
                        stats,
                    );
                }
            }
            PathEvent::Closed {
                id,
                remote_addr,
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
                        &remote_addr,
                        Some(&interfaces),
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
                id, remote_addr, ..
            } => {
                if let Some(kind) = classify(&remote_addr) {
                    let paths = connection.paths();
                    let (quality, stats) = paths
                        .get(id)
                        .map(|path| observed_stats(path.stats(), true))
                        .unzip();
                    let path = id.to_string();
                    report(
                        "member-path",
                        "selected",
                        json!({
                            "fromPathId": selected.replace(path.clone()),
                            "pathId": path,
                            "kind": kind,
                            "addressScope": transport_address_scope(&remote_addr, Some(&interfaces))
                                .map(iroh::AddressScope::as_str),
                            "transport": path_transport_detail_with_interfaces(
                                &remote_addr,
                                Some(&interfaces),
                            ),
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
    remote_addr: &TransportAddr,
    interfaces: Option<&iroh::address_scope::InterfaceState>,
    stats: Option<PathStats>,
) {
    let (quality, stats) = stats.map(|stats| observed_stats(stats, true)).unzip();
    report(
        "member-path",
        result,
        json!({
            "pathId": id,
            "kind": kind,
            "addressScope": transport_address_scope(remote_addr, interfaces)
                .map(iroh::AddressScope::as_str),
            "transport": path_transport_detail_with_interfaces(remote_addr, interfaces),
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

pub(crate) fn transport_address_scope(
    address: &TransportAddr,
    interfaces: Option<&iroh::address_scope::InterfaceState>,
) -> Option<iroh::AddressScope> {
    Path::observe_address(address, interfaces, crate::path_selection::tcp_socket)
        .and_then(|(_, scope)| scope)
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

pub(crate) fn path_transport_detail(address: &TransportAddr) -> Value {
    path_transport_detail_with_interfaces(address, None)
}

pub(crate) fn path_transport_detail_with_interfaces(
    address: &TransportAddr,
    interfaces: Option<&iroh::address_scope::InterfaceState>,
) -> Value {
    if let Some((socket, scope)) =
        Path::observe_address(address, interfaces, crate::path_selection::tcp_socket)
    {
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
            "lostPackets": sample.lost_packets,
            "txDatagrams": sample.tx_datagrams,
            "rxDatagrams": sample.rx_datagrams,
            "cwndBytes": sample.cwnd_bytes,
            "congestionEvents": sample.raw_congestion_events,
            "spuriousCongestionEvents": sample.spurious_congestion_events,
            "ptoCount": sample.pto_count,
            "currentMtu": sample.current_mtu,
        })
    });
    (quality, detail)
}

pub(crate) fn path_stats_detail(stats: PathStats) -> Value {
    observed_stats(stats, true).1.expect("detail requested")
}

pub(crate) fn path_details_snapshot(
    connection: &MemberConnection,
    classify: &impl Fn(&TransportAddr) -> Option<MemberPathKind>,
) -> Vec<Value> {
    path_details_snapshot_with_interfaces(connection, classify, None)
}

pub(crate) fn path_details_snapshot_with_interfaces(
    connection: &MemberConnection,
    classify: &impl Fn(&TransportAddr) -> Option<MemberPathKind>,
    interfaces: Option<&iroh::address_scope::InterfaceState>,
) -> Vec<Value> {
    let mut details = Vec::new();
    data_paths(connection, classify, interfaces, Some(&mut details));
    details
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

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

        assert_eq!(path_transport_detail(&lan)["addressScope"], "private-lan");
        assert_eq!(path_transport_detail(&lan)["ipScope"], "private-lan");
        assert_eq!(path_transport_detail(&ula)["addressScope"], "private-lan");
        assert_eq!(path_transport_detail(&public)["addressScope"], "public");
        assert_eq!(path_transport_detail(&overlay)["addressScope"], "overlay");
        assert_eq!(path_transport_detail(&overlay)["ipScope"], "overlay");

        // RFC 1918 address belonging to a local WireGuard tunnel interface must be classified as overlay.
        let wg_state = netwatch::interfaces::State::from_interfaces(
            vec![netwatch::interfaces::Interface::from_spec(
                netwatch::interfaces::InterfaceSpec {
                    name: "wg0".to_string(),
                    index: 9,
                    is_up: true,
                    addrs: vec![netwatch::interfaces::IpNet::V4(
                        netwatch::interfaces::Ipv4Net::new(Ipv4Addr::new(10, 9, 0, 1), 24).unwrap(),
                    )],
                    kind: netwatch::interfaces::InterfaceKind::Tunnel,
                    ..Default::default()
                },
            )],
            None,
        );
        let wg_peer = TransportAddr::Ip(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(10, 9, 0, 2)),
            4433,
        ));
        let detail = path_transport_detail_with_interfaces(&wg_peer, Some(&wg_state));
        assert_eq!(detail["addressScope"], "overlay");
        assert_eq!(detail["ipScope"], "overlay");
        let tcp = TransportAddr::Custom(miocube_core::transport_ids::tcp_address(
            "10.9.0.2:4433".parse().unwrap(),
        ));
        let detail = path_transport_detail_with_interfaces(&tcp, Some(&wg_state));
        assert_eq!(detail["transport"], "tcp");
        assert_eq!(detail["addressScope"], "overlay");
        assert_eq!(
            transport_address_scope(&tcp, Some(&wg_state)),
            transport_address_scope(&wg_peer, Some(&wg_state))
        );
    }
}

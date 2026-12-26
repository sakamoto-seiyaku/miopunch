#[cfg(any(test, all(windows, feature = "host-runtime")))]
use std::path::PathBuf;
use std::{collections::BTreeMap, time::Duration};

#[cfg(feature = "host-runtime")]
use std::{
    future::Future,
    sync::{Arc, Mutex},
};

#[cfg(any(windows, test, not(feature = "host-runtime")))]
use miocube_types::host_ipc::{
    LinkThroughputFailureDto, LinkThroughputStopReasonDto, ThroughputObservation,
    ThroughputResultDto, ThroughputSampleDto,
};
#[cfg(any(windows, test, not(feature = "host-runtime")))]
use miocube_types::links::LinkThroughputMode;
use miocube_types::links::MemberPathKind;
use miocube_types::{
    NetworkId, NodeId,
    host_ipc::{
        MemberLinkDto, MemberLinkPathDto, MemberLinksDto, MemberPingDto, MemberPingStageDto,
    },
};
#[cfg(all(feature = "host-runtime", any(windows, test)))]
use std::{
    io,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(feature = "host-runtime")]
use miocube_native::{
    management_auth::NetworkAnchor,
    native_client::{EndpointId, MemberAcquisition, MemberLinks, MemberPing},
    protocol_types::node_id,
};
#[cfg(all(feature = "host-runtime", any(windows, test)))]
use miocube_native::{
    native_client::{
        LinkLog, LinkThroughputFailure, LinkThroughputResult, LinkThroughputSample, NativeClient,
    },
    windows_service::user_bridge::UserBridgeCancellationToken as StopToken,
};
use nsh_core::{
    element::{AnyElement, dynamic, each, when},
    prelude::*,
};
#[cfg(feature = "host-runtime")]
use tokio::{
    task::{AbortHandle, JoinSet},
    time::{Instant, sleep_until},
};

#[cfg(any(test, feature = "host-runtime"))]
use crate::diagnostics;
use crate::{
    Ui,
    diagnostics::{DiagnosticError, LinkDiagnostic, PeerDiagnostic, sanitize_diagnostic_text},
    node, peer_label,
    ui_kit::{self, ButtonVariant, Tone},
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct PeerPathFacts {
    pub(crate) connected: bool,
    pub(crate) selected_path: bool,
    pub(crate) kind: Option<MemberPathKind>,
    pub(crate) address_scope: Option<String>,
    pub(crate) relay_via: Option<NodeId>,
    pub(crate) rtt_ms: Option<u64>,
    pub(crate) lost_packets: Option<u64>,
    pub(crate) ping_in_flight: bool,
    pub(crate) last_ping_failed: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FleetLinkFacts {
    pub(crate) ready: bool,
    pub(crate) connected_peers: usize,
    pub(crate) lan_direct_peers: usize,
    pub(crate) wan_or_relay_peers: usize,
    pub(crate) member_data_relay_available: bool,
    pub(crate) member_data_relay_enabled: bool,
}

impl Default for FleetLinkFacts {
    fn default() -> Self {
        Self {
            ready: false,
            connected_peers: 0,
            lan_direct_peers: 0,
            wan_or_relay_peers: 0,
            member_data_relay_available: true,
            member_data_relay_enabled: true,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Snapshot {
    current: Option<MemberLinksDto>,
    current_seq: u64,
    pings: BTreeMap<NodeId, Ping>,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    throughput: BTreeMap<NodeId, Throughput>,
    #[cfg(any(test, all(windows, feature = "host-runtime")))]
    log: Option<LogAccess>,
    log_error: Option<DiagnosticError>,
}

// current_seq orders incoming observations; it isn't a displayed change.
impl PartialEq for Snapshot {
    fn eq(&self, other: &Self) -> bool {
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        if self.throughput != other.throughput {
            return false;
        }
        #[cfg(any(test, all(windows, feature = "host-runtime")))]
        if self.log != other.log {
            return false;
        }
        self.current == other.current
            && self.pings == other.pings
            && self.log_error == other.log_error
    }
}

#[cfg(test)]
#[test]
fn ordering_alone_does_not_invalidate_the_links_view() {
    let a = Snapshot::default();
    let b = Snapshot {
        current_seq: 42,
        ..a.clone()
    };
    assert!(a == b);
}

#[cfg(any(test, all(windows, feature = "host-runtime")))]
#[derive(Clone, PartialEq)]
pub(crate) enum LogAccess {
    Local(PathBuf),
    Redacted(String),
}

#[derive(Clone, PartialEq)]
struct Ping {
    active_run: Option<u64>,
    last: Option<MemberPingDto>,
    connection: &'static str,
    error_seq: Option<u64>,
    sample: Option<u64>,
    control_error: Option<String>,
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
#[derive(Clone, PartialEq)]
#[cfg_attr(not(feature = "host-runtime"), allow(dead_code))] // Constructed from host probe events.
enum Throughput {
    Running {
        run_id: u64,
        stopping: bool,
        mode: LinkThroughputMode,
        latest: Option<ThroughputSampleDto>,
    },
    Finished(ThroughputResultDto),
    Stopped {
        mode: LinkThroughputMode,
        latest: Option<ThroughputSampleDto>,
        interrupted: bool,
    },
}

impl Snapshot {
    #[cfg(all(test, feature = "host-runtime"))]
    pub(crate) fn from_test_parts(current: Option<MemberLinks>, log_path: Option<PathBuf>) -> Self {
        Self {
            current: current.as_ref().map(MemberLinksDto::from),
            log: log_path.map(LogAccess::Local),
            ..Default::default()
        }
    }

    #[cfg(all(test, feature = "host-runtime"))]
    pub(crate) fn set_test_ping_running(&mut self, peer: EndpointId, run_id: u64) {
        self.pings.insert(
            node_id(peer),
            Ping {
                active_run: Some(run_id),
                last: None,
                connection: "",
                error_seq: None,
                sample: None,
                control_error: None,
            },
        );
    }

    #[cfg(all(test, feature = "host-runtime"))]
    pub(crate) fn stop_test_ping(&mut self, peer: EndpointId) {
        if let Some(ping) = self.pings.get_mut(&node_id(peer)) {
            ping.active_run = None;
        }
    }

    #[cfg(all(feature = "host-runtime", any(windows, test)))]
    pub(crate) fn begin_throughput(
        &mut self,
        network: NetworkAnchor,
        peer: EndpointId,
        run_id: u64,
        mode: LinkThroughputMode,
    ) -> bool {
        if !self.contains(network, peer) || self.throughput_running(node_id(peer)) {
            return false;
        }
        self.throughput.insert(
            node_id(peer),
            Throughput::Running {
                run_id,
                stopping: false,
                mode,
                latest: None,
            },
        );
        true
    }

    #[cfg(all(feature = "host-runtime", any(windows, test)))]
    pub(crate) fn update_throughput(
        &mut self,
        network: NetworkAnchor,
        peer: EndpointId,
        run_id: u64,
        sample: LinkThroughputSample,
    ) -> bool {
        if !self.contains(network, peer) {
            return false;
        }
        if let Some(Throughput::Running {
            run_id: active_run,
            latest,
            ..
        }) = self.throughput.get_mut(&node_id(peer))
            && *active_run == run_id
        {
            *latest = Some(ThroughputSampleDto::from(&sample));
            return true;
        }
        false
    }

    #[cfg(all(feature = "host-runtime", any(windows, test)))]
    pub(crate) fn finish_throughput(
        &mut self,
        network: NetworkAnchor,
        peer: EndpointId,
        run_id: u64,
        result: LinkThroughputResult,
    ) {
        if self.contains(network, peer)
            && let Some(probe) = self.throughput.get_mut(&node_id(peer))
            && let Throughput::Running {
                run_id: current,
                mode,
                latest,
                stopping,
            } = probe
            && *current == run_id
        {
            // Never attribute another mode's counters to the stopped probe.
            *probe = if *mode == result.mode {
                Throughput::Finished(ThroughputResultDto::from(&result))
            } else {
                Throughput::Stopped {
                    mode: *mode,
                    latest: latest.take(),
                    interrupted: !*stopping,
                }
            };
        }
    }

    #[cfg(all(feature = "host-runtime", any(windows, test)))]
    pub(crate) fn cancel_throughput(&mut self, network: NetworkAnchor, peer: EndpointId) -> bool {
        if self.contains(network, peer)
            && let Some(Throughput::Running { stopping, .. }) =
                self.throughput.get_mut(&node_id(peer))
        {
            *stopping = true;
            return true;
        }
        false
    }

    #[cfg(all(feature = "host-runtime", any(windows, test)))]
    fn interrupt_throughput(&mut self, peer: EndpointId, run_id: u64) {
        if let Some(probe) = self.throughput.get_mut(&node_id(peer))
            && let Throughput::Running {
                run_id: active,
                mode,
                latest,
                ..
            } = probe
            && *active == run_id
        {
            *probe = Throughput::Stopped {
                mode: *mode,
                latest: latest.take(),
                interrupted: true,
            };
        }
    }

    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    fn throughput_run_id(&self, peer: NodeId) -> Option<u64> {
        match self.throughput.get(&peer) {
            Some(Throughput::Running { run_id, .. }) => Some(*run_id),
            _ => None,
        }
    }

    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    fn throughput_running(&self, peer: NodeId) -> bool {
        self.throughput_run_id(peer).is_some()
    }

    #[cfg(any(test, all(windows, feature = "host-runtime")))]
    pub(crate) fn log_access(&self) -> Option<&LogAccess> {
        self.log.as_ref()
    }

    #[cfg(feature = "host-runtime")]
    fn contains(&self, network: NetworkAnchor, peer: EndpointId) -> bool {
        self.peer_link(network.into(), node_id(peer)).is_some()
    }

    fn peer_link(&self, network: NetworkId, peer: NodeId) -> Option<&MemberLinkDto> {
        let links = self
            .current
            .as_ref()
            .filter(|links| links.network == network)?;
        links.peers.iter().find(|row| row.peer == peer)
    }

    #[cfg(feature = "host-runtime")]
    fn retain_current_probes(&mut self) {
        let current = &self.current;
        let present = |peer: &NodeId| {
            current
                .as_ref()
                .is_some_and(|links| links.peers.iter().any(|row| row.peer == *peer))
        };
        self.pings.retain(|peer, _| present(peer));
        #[cfg(any(windows, test))]
        self.throughput.retain(|peer, _| present(peer));
    }

    #[cfg(all(test, feature = "host-runtime"))]
    pub(crate) fn current_links(&self) -> Option<&MemberLinksDto> {
        self.current.as_ref()
    }

    #[cfg(all(test, feature = "host-runtime"))]
    pub(crate) fn last_ping_request_id(&self, peer: &EndpointId) -> Option<usize> {
        self.pings
            .get(&node_id(*peer))
            .and_then(|ping| ping.last.as_ref())
            .map(|ping| ping.request_id)
    }

    #[cfg(any(test, all(windows, feature = "host-runtime")))]
    pub(crate) fn set_log_status(&mut self, log: Option<LogAccess>, error: Option<String>) {
        self.log = log;
        self.log_error = diagnostics::sync_error(self.log_error.as_ref(), error);
    }

    pub(crate) fn log_notice(&self) -> Option<String> {
        self.log_error
            .as_ref()
            .map(|error| format!("日志未在记录 · {}", error.text))
    }

    #[cfg(feature = "host-runtime")]
    pub(crate) fn refresh(&mut self, seq: u64, current: Option<MemberLinks>) {
        if seq >= self.current_seq {
            self.current_seq = seq;
            let current = current.as_ref().map(MemberLinksDto::from);
            if self.current.as_ref().map(|links| links.network)
                != current.as_ref().map(|links| links.network)
            {
                self.pings.clear();
                #[cfg(any(windows, test))]
                self.throughput.clear();
            }
            self.current = current;
            self.retain_current_probes();
        }
    }

    #[cfg(all(feature = "host-runtime", any(windows, test, target_os = "android")))]
    pub(crate) fn ping_control_error(&mut self, peer: EndpointId, message: String) {
        if let Some(ping) = self.pings.get_mut(&node_id(peer))
            && ping.active_run.is_some()
        {
            ping.control_error = Some(sanitize_diagnostic_text(&message));
        }
    }

    /// Records a Ping round, refreshing the link list only when the host
    /// provided one. Returns whether the current probe should continue.
    #[cfg(feature = "host-runtime")]
    pub(crate) fn apply_ping_round(
        &mut self,
        network: NetworkAnchor,
        peer: EndpointId,
        run_id: u64,
        result: MemberPing,
        seq: u64,
        current: Option<MemberLinks>,
    ) -> bool {
        let still_running = self
            .pings
            .get(&node_id(peer))
            .is_some_and(|ping| ping.active_run == Some(run_id));
        if !still_running {
            return false;
        }
        if result.network != network
            || current
                .as_ref()
                .is_some_and(|links| links.network != network)
        {
            self.pings.remove(&node_id(peer));
            return false;
        }
        // Polls and completed probes share the host sample clock. A newer
        // poll may replace the paths, but never consumes a Ping observation.
        if self.pings[&node_id(peer)]
            .sample
            .is_some_and(|sample| sample >= seq)
        {
            return true;
        }
        if let Some(current) = current.filter(|_| seq >= self.current_seq) {
            self.current_seq = seq;
            self.current = Some(MemberLinksDto::from(&current));
            self.retain_current_probes();
        }
        let Some(ping) = self
            .pings
            .get_mut(&node_id(peer))
            .filter(|ping| ping.active_run == Some(run_id))
        else {
            return false;
        };
        ping.sample = Some(seq);
        ping.control_error = None;
        ping.error_seq = if result.failure.is_some() {
            Some(diagnostics::next_error_seq())
        } else {
            None
        };
        ping.connection = acquisition_label(&result);
        ping.last = Some(MemberPingDto::from(&result));
        true
    }

    pub(crate) fn diagnostic(&self, devices: &[node::Device]) -> LinkDiagnostic {
        #[cfg(not(any(test, all(windows, feature = "host-runtime"))))]
        let log_name = None;
        #[cfg(any(test, all(windows, feature = "host-runtime")))]
        let log_name = self.log.as_ref().and_then(|log| match log {
            LogAccess::Local(path) => log_basename(path),
            LogAccess::Redacted(name) => Some(name.clone()),
        });
        let mut latest_error = self.log_error.clone();

        let Some(current) = &self.current else {
            let total_peers = devices.iter().filter(|device| !device.own).count();
            return LinkDiagnostic {
                link_line: format!("链路：会话 0/{total_peers} · 当前无连接 · 未就绪"),
                peer_lines: Vec::new(),
                log_name,
                latest_error,
            };
        };

        let relay_status = if !current.member_data_relay_available {
            "中继禁用"
        } else if current.member_data_relay_enabled {
            "中继开"
        } else {
            "中继关"
        };

        let mut peers = Vec::with_capacity(current.peers.len());
        for link in &current.peers {
            let label = peer_label(devices, &link.peer.to_string());
            let ping = self.pings.get(&link.peer);
            let ping_note = match ping {
                Some(Ping {
                    last: Some(result),
                    error_seq,
                    connection,
                    ..
                }) => {
                    if let Some(failure) = &result.failure {
                        let candidate = DiagnosticError {
                            seq: error_seq.unwrap_or(0),
                            text: sanitize_diagnostic_text(&format!(
                                "Ping #{} {} · {}",
                                result.request_id,
                                ping_stage_label(failure.stage),
                                failure.reason
                            )),
                        };
                        if !candidate.text.is_empty()
                            && latest_error
                                .as_ref()
                                .is_none_or(|prev| candidate.seq >= prev.seq)
                        {
                            latest_error = Some(candidate);
                        }
                    }
                    format!(" · {}", ping_message(result, connection))
                }
                Some(Ping {
                    active_run: Some(_),
                    last: None,
                    ..
                }) => " · Ping 进行中…".into(),
                _ => String::new(),
            };

            if let Some(session) = &link.session {
                let selected = session.paths.iter().find(|path| path.selected);
                let route = selected.map_or_else(
                    || "未选中路径".to_owned(),
                    |path| path_label(path, devices, true),
                );
                let rtt = path_rtt_label(selected.and_then(|path| path.rtt_us));
                let lost_packets = format_lost_packets(selected.and_then(|path| path.lost_packets));
                peers.push(PeerDiagnostic {
                    label,
                    connected: true,
                    path_count: session.paths.len(),
                    route,
                    rtt,
                    lost_packets,
                    ping_note,
                });
            } else {
                peers.push(PeerDiagnostic {
                    label,
                    connected: false,
                    path_count: 0,
                    route: "当前无连接".to_owned(),
                    rtt: path_rtt_label(None),
                    lost_packets: "—".to_owned(),
                    ping_note,
                });
            }
        }

        let total_peers = peers.len();
        let connected: Vec<&PeerDiagnostic> = peers.iter().filter(|peer| peer.connected).collect();
        let link_line = match connected.as_slice() {
            [] => format!("链路：会话 0/{total_peers} · 当前无连接 · {relay_status}"),
            [single] => format!(
                "链路：会话 1/{total_peers} · {} {} · RTT {} · 丢包 {} · {relay_status}",
                single.label, single.route, single.rtt, single.lost_packets
            ),
            many => {
                let joined = many
                    .iter()
                    .map(|peer| peer.compact_connected())
                    .collect::<Vec<_>>()
                    .join(" / ");
                format!(
                    "链路：会话 {}/{total_peers} · {joined} · {relay_status}",
                    many.len()
                )
            }
        };

        let peer_lines = peers
            .iter()
            .map(|peer| sanitize_diagnostic_text(&peer.clipboard_line()))
            .collect();

        LinkDiagnostic {
            link_line,
            peer_lines,
            log_name,
            latest_error,
        }
    }

    pub(crate) fn peer_route_label(&self, peer_id: &str, devices: &[node::Device]) -> String {
        let Ok(peer) = peer_id.parse::<NodeId>() else {
            return "当前无连接".to_owned();
        };
        let Some(link) = self
            .current
            .as_ref()
            .and_then(|current| current.peers.iter().find(|row| row.peer == peer))
        else {
            return "当前无连接".to_owned();
        };
        Self::route_label(link, |path| path_label(path, devices, false))
    }

    pub(crate) fn peer_path_facts(&self, peer_id: &str) -> PeerPathFacts {
        let Ok(peer) = peer_id.parse::<NodeId>() else {
            return PeerPathFacts::default();
        };
        let ping = self.pings.get(&peer);
        let ping_in_flight = ping.is_some_and(|p| p.active_run.is_some());
        let last_ping_failed = ping.is_some_and(|p| {
            p.control_error.is_some() || p.last.as_ref().is_some_and(|r| r.failure.is_some())
        });
        let Some(link) = self
            .current
            .as_ref()
            .and_then(|current| current.peers.iter().find(|row| row.peer == peer))
        else {
            return PeerPathFacts {
                ping_in_flight,
                last_ping_failed,
                ..PeerPathFacts::default()
            };
        };
        let Some(session) = &link.session else {
            return PeerPathFacts {
                ping_in_flight,
                last_ping_failed,
                ..PeerPathFacts::default()
            };
        };
        let selected = session.paths.iter().find(|path| path.selected);
        PeerPathFacts {
            connected: true,
            selected_path: selected.is_some(),
            kind: selected.map(|p| p.kind),
            address_scope: selected.and_then(|p| p.address_scope.clone()),
            relay_via: selected.and_then(|p| p.relay_via),
            rtt_ms: selected.and_then(|p| p.rtt_us).map(|us| (us + 500) / 1000),
            lost_packets: selected.and_then(|p| p.lost_packets),
            ping_in_flight,
            last_ping_failed,
        }
    }

    pub(crate) fn fleet_link_facts(&self) -> FleetLinkFacts {
        let Some(current) = &self.current else {
            return FleetLinkFacts::default();
        };
        let mut connected_peers = 0usize;
        let mut lan_direct_peers = 0usize;
        let mut wan_or_relay_peers = 0usize;
        for link in &current.peers {
            if let Some(session) = &link.session {
                connected_peers += 1;
                if let Some(sel) = session.paths.iter().find(|p| p.selected) {
                    if sel.kind == MemberPathKind::Direct
                        && sel.address_scope.as_deref() == Some("private-lan")
                    {
                        lan_direct_peers += 1;
                    } else {
                        wan_or_relay_peers += 1;
                    }
                }
            }
        }
        FleetLinkFacts {
            ready: true,
            connected_peers,
            lan_direct_peers,
            wan_or_relay_peers,
            member_data_relay_available: current.member_data_relay_available,
            member_data_relay_enabled: current.member_data_relay_enabled,
        }
    }

    pub(super) fn card_routes(
        &self,
        labels: &BTreeMap<NodeId, String>,
    ) -> BTreeMap<NodeId, String> {
        let mut routes = BTreeMap::new();
        if let Some(current) = &self.current {
            for link in &current.peers {
                let route = Self::route_label(link, |path| {
                    if let Some(via) = path.relay_via
                        && let Some(label) = labels.get(&via)
                    {
                        return format!("经 {label} 中继");
                    }
                    path_label(path, &[], false)
                });
                routes.insert(link.peer, route);
            }
        }
        routes
    }

    fn route_label(
        link: &MemberLinkDto,
        label: impl FnOnce(&MemberLinkPathDto) -> String,
    ) -> String {
        let Some(session) = &link.session else {
            return "当前无连接".to_owned();
        };
        let selected = session.paths.iter().find(|path| path.selected);
        let route = selected.map_or_else(|| "未选中路径".to_owned(), label);
        match selected.and_then(|path| path.rtt_us) {
            Some(us) => format!("{route} {}", format_rtt_us(us)),
            None => route,
        }
    }
}

#[cfg(any(test, all(windows, feature = "host-runtime")))]
pub(crate) fn log_basename(path: &std::path::Path) -> Option<String> {
    path.to_string_lossy()
        .rsplit(['/', '\\'])
        .find(|segment| !segment.is_empty())
        .map(ToOwned::to_owned)
}

#[cfg(feature = "host-runtime")]
#[derive(Default)]
pub(crate) struct Controller {
    #[cfg(any(windows, test))]
    log: Option<LinkLog>,
    tasks: JoinSet<()>,
    running: BTreeMap<EndpointId, (u64, AbortHandle)>,
    #[cfg(any(windows, test))]
    throughput_tasks: BTreeMap<EndpointId, ThroughputTask>,
    next_run_id: u64,
    snapshot_seq: Arc<tokio::sync::Mutex<u64>>,
}

#[cfg(all(feature = "host-runtime", any(windows, test)))]
struct ThroughputTask {
    run_id: u64,
    handle: AbortHandle,
    stop: StopToken,
}

#[cfg(all(feature = "host-runtime", any(windows, test)))]
#[derive(Clone)]
pub(crate) struct ThroughputReporter {
    view: Arc<Mutex<node::Snapshot>>,
    network: NetworkAnchor,
    peer: EndpointId,
    run_id: u64,
}

#[cfg(all(feature = "host-runtime", any(windows, test)))]
impl ThroughputReporter {
    pub(crate) fn sample(&self, sample: LinkThroughputSample) -> bool {
        let current = self
            .view
            .lock()
            .expect("onboarding view state")
            .links
            .update_throughput(self.network, self.peer, self.run_id, sample);
        if current {
            node::view_updates().send_replace(());
        }
        current
    }
}

#[cfg(feature = "host-runtime")]
impl Controller {
    #[cfg(any(windows, test))]
    pub(crate) fn start(base: &Path, state: &Mutex<node::Snapshot>) -> Self {
        let log = match open_log(base) {
            Ok((path, log)) => {
                state
                    .lock()
                    .expect("onboarding view state")
                    .links
                    .set_log_status(Some(LogAccess::Local(path)), None);
                Some(log)
            }
            Err(error) => {
                state
                    .lock()
                    .expect("onboarding view state")
                    .links
                    .set_log_status(None, Some(format!("无法创建本次日志 · {error}")));
                None
            }
        };
        Self {
            log,
            ..Self::default()
        }
    }

    pub(crate) fn sequence(&self) -> Arc<tokio::sync::Mutex<u64>> {
        self.snapshot_seq.clone()
    }

    pub(crate) async fn next_seq(&self) -> u64 {
        let mut seq = self.snapshot_seq.lock().await;
        *seq += 1;
        *seq
    }

    #[cfg(any(windows, test))]
    pub(crate) fn disconnect_probes(&mut self, view: &mut Snapshot) {
        for (peer, task) in std::mem::take(&mut self.throughput_tasks) {
            task.stop.cancel();
            task.handle.abort();
            view.interrupt_throughput(peer, task.run_id);
        }
        for (peer, (run_id, handle)) in std::mem::take(&mut self.running) {
            handle.abort();
            if let Some(ping) = view.pings.get_mut(&node_id(peer))
                && ping.active_run == Some(run_id)
            {
                ping.active_run = None;
            }
        }
    }

    pub(crate) fn refresh(&mut self, view: &mut Snapshot, seq: u64, current: Option<MemberLinks>) {
        #[cfg(any(windows, test))]
        if let Some(log) = self.log.as_ref() {
            let status = log.status();
            let path = status.path();
            let access = std::fs::File::open(path)
                .and_then(|file| file.metadata())
                .is_ok_and(|metadata| metadata.is_file())
                .then(|| LogAccess::Local(path.to_owned()));
            let error = status
                .write_error()
                .map(|error| format!("日志写入失败 · {error}"));
            view.set_log_status(access, error);
        }
        view.refresh(seq, current);
        self.running.retain(|peer, (run_id, handle)| {
            let active = view
                .pings
                .get(&node_id(*peer))
                .is_some_and(|ping| ping.active_run == Some(*run_id));
            if !active {
                handle.abort();
            }
            active
        });
        #[cfg(any(windows, test))]
        self.throughput_tasks.retain(|peer, task| {
            let active = view.throughput_run_id(node_id(*peer)) == Some(task.run_id);
            if !active && !task.handle.is_finished() {
                task.stop.cancel();
            }
            active
        });
        while self.tasks.try_join_next().is_some() {}
    }

    pub(crate) fn start_ping_with<F, Fut>(
        &mut self,
        view: Arc<Mutex<node::Snapshot>>,
        network: NetworkAnchor,
        peer: EndpointId,
        interval: Duration,
        mut probe: F,
    ) where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = (MemberPing, u64, Option<MemberLinks>)> + Send,
    {
        let mut state = view.lock().expect("onboarding view state");
        if !state.links.contains(network, peer)
            || state
                .links
                .pings
                .get(&node_id(peer))
                .is_some_and(|ping| ping.active_run.is_some())
        {
            return;
        }
        self.next_run_id = self.next_run_id.wrapping_add(1);
        let run_id = self.next_run_id;
        let task_view = view.clone();
        let task = self.tasks.spawn(async move {
            loop {
                if task_view
                    .lock()
                    .expect("onboarding view state")
                    .links
                    .pings
                    .get(&node_id(peer))
                    .and_then(|ping| ping.active_run)
                    != Some(run_id)
                {
                    return;
                }
                let next = Instant::now() + interval;
                let (result, seq, current) = probe().await;
                let keep_going = {
                    let mut state = task_view.lock().expect("onboarding view state");
                    state
                        .links
                        .apply_ping_round(network, peer, run_id, result, seq, current)
                };
                node::view_updates().send_replace(());
                if !keep_going {
                    return;
                }
                sleep_until(next).await;
            }
        });
        state.links.pings.insert(
            node_id(peer),
            Ping {
                active_run: Some(run_id),
                last: None,
                connection: "",
                error_seq: None,
                sample: None,
                control_error: None,
            },
        );
        if let Some((_, previous)) = self.running.insert(peer, (run_id, task)) {
            previous.abort();
        }
    }

    pub(crate) fn stop_ping(
        &mut self,
        view: &Mutex<node::Snapshot>,
        network: NetworkAnchor,
        peer: EndpointId,
    ) {
        let mut state = view.lock().expect("onboarding view state");
        if state.links.contains(network, peer)
            && let Some(ping) = state.links.pings.get_mut(&node_id(peer))
            && ping.active_run.take().is_some()
            && let Some((_, handle)) = self.running.remove(&peer)
        {
            ping.control_error = None;
            handle.abort();
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) fn start_native_throughput(
        &mut self,
        view: Arc<Mutex<node::Snapshot>>,
        network: NetworkAnchor,
        peer: EndpointId,
        mode: LinkThroughputMode,
        client: &NativeClient,
    ) {
        self.start_throughput(view, network, peer, mode, |_, reporter| {
            let run = client.reserve_link_throughput(peer, mode)?;
            let stop = run.stop_token();
            Ok((stop, async move {
                let result = run
                    .run(|sample| {
                        reporter.sample(sample);
                    })
                    .await;
                Some(result)
            }))
        });
    }

    #[cfg(any(windows, test))]
    pub(crate) fn start_throughput<Fut>(
        &mut self,
        view: Arc<Mutex<node::Snapshot>>,
        network: NetworkAnchor,
        peer: EndpointId,
        mode: LinkThroughputMode,
        reserve: impl FnOnce(u64, ThroughputReporter) -> Result<(StopToken, Fut), LinkThroughputFailure>,
    ) where
        Fut: Future<Output = Option<LinkThroughputResult>> + Send + 'static,
    {
        self.next_run_id = self.next_run_id.wrapping_add(1);
        let run_id = self.next_run_id;
        if !view
            .lock()
            .expect("onboarding view state")
            .links
            .begin_throughput(network, peer, run_id, mode)
        {
            return;
        }
        let reporter = ThroughputReporter {
            view,
            network,
            peer,
            run_id,
        };
        let (stop, future) = match reserve(run_id, reporter.clone()) {
            Ok(run) => run,
            Err(failure) => {
                reporter
                    .view
                    .lock()
                    .expect("onboarding view state")
                    .links
                    .finish_throughput(
                        network,
                        peer,
                        run_id,
                        LinkThroughputResult::failed(mode, failure),
                    );
                return;
            }
        };
        let handle = self.tasks.spawn(async move {
            let result = future.await;
            let mut state = reporter.view.lock().expect("onboarding view state");
            match result {
                Some(result) => state.links.finish_throughput(network, peer, run_id, result),
                None => state.links.interrupt_throughput(peer, run_id),
            }
            drop(state);
            node::view_updates().send_replace(());
        });
        let task = ThroughputTask {
            run_id,
            handle,
            stop,
        };
        if let Some(previous) = self.throughput_tasks.insert(peer, task) {
            previous.stop.cancel();
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) fn stop_throughput(
        &mut self,
        view: &Mutex<node::Snapshot>,
        network: NetworkAnchor,
        peer: EndpointId,
    ) {
        let mut state = view.lock().expect("onboarding view state");
        if let Some(task) = self.throughput_tasks.get(&peer)
            && state.links.throughput_run_id(node_id(peer)) == Some(task.run_id)
            && state.links.cancel_throughput(network, peer)
        {
            // Stop is a request. Only the matching finish or disconnect settles it.
            task.stop.cancel();
        }
    }

    #[cfg(any(windows, target_os = "android", test))]
    pub(crate) async fn stop_probes(&mut self) {
        self.tasks.shutdown().await;
        self.running.clear();
        #[cfg(any(windows, test))]
        self.throughput_tasks.clear();
    }

    #[cfg(any(windows, test))]
    pub(crate) fn finish_log(&mut self) {
        if let Some(log) = self.log.take() {
            let _ = log.finish();
        }
    }
}

#[cfg(all(feature = "host-runtime", any(windows, test)))]
fn open_log(base: &Path) -> io::Result<(PathBuf, LinkLog)> {
    let directory = base.join("logs");
    std::fs::create_dir_all(&directory)?;
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    let path = directory.join(format!(
        "link-{}-{}.log",
        started.as_millis(),
        std::process::id()
    ));
    let log = LinkLog::start(&path)?;
    Ok((path, log))
}

// Only the native command channel needs cryptographic keys. Rendering,
// including relay labels, never parses a runtime endpoint or address scope.
#[cfg(feature = "host-runtime")]
fn send_probe(
    ui: Ui,
    network: NetworkId,
    peer: NodeId,
    action: impl FnOnce(NetworkAnchor, EndpointId) -> node::Action,
) {
    match (
        network.try_into(),
        miocube_native::protocol_types::endpoint_id(peer),
    ) {
        (Ok(network), Ok(peer)) => ui.send(action(network, peer)),
        _ => ui.message.set("无法识别链路的网络或设备标识。".into()),
    }
}

#[cfg(not(feature = "host-runtime"))]
fn send_probe(
    ui: Ui,
    network: NetworkId,
    peer: NodeId,
    action: impl FnOnce(NetworkId, NodeId) -> node::Action,
) {
    ui.send(action(network, peer));
}

pub(crate) fn start_peer_ping(ui: Ui, peer_id: &str) -> bool {
    let target = ui.state.with_untracked(|s| {
        let facts = s.links.peer_path_facts(peer_id);
        if facts.ping_in_flight {
            return None;
        }
        let peer = peer_id.parse::<NodeId>().ok()?;
        let current = s.links.current.as_ref()?;
        current
            .peers
            .iter()
            .any(|row| row.peer == peer)
            .then_some((current.network, peer))
    });
    let Some((network, peer)) = target else {
        return false;
    };
    send_probe(ui, network, peer, node::Action::StartPing);
    true
}

#[derive(Clone, Copy)]
pub(crate) struct Panel {
    expanded: Signal<Option<(NetworkId, NodeId)>>,
}

impl Panel {
    pub(crate) fn new() -> Self {
        Self {
            expanded: signal(None),
        }
    }

    pub(crate) fn render(self, ui: Ui) -> AnyElement {
        let log_notice = computed(move || ui.state.with(|state| state.links.log_notice()));
        let relay_availability = computed(move || {
            ui.state.with(|state| {
                state
                    .links
                    .current
                    .as_ref()
                    .map(|links| links.member_data_relay_available)
            })
        });
        let has_no_peers = computed(move || {
            ui.state.with(|state| {
                state
                    .links
                    .current
                    .as_ref()
                    .is_some_and(|links| links.peers.is_empty())
            })
        });
        let peer_keys = computed(move || {
            ui.state.with(|state| {
                state
                    .links
                    .current
                    .as_ref()
                    .map(|links| {
                        links
                            .peers
                            .iter()
                            .map(|row| (links.network, row.peer))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            })
        });

        let p = ui_kit::palette(false);
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        let relay_toggle_btn = view().child(when(
            move || relay_availability.get() == Some(true),
            move || {
                let enabled = computed(move || {
                    ui.state.with(|state| {
                        state
                            .links
                            .current
                            .as_ref()
                            .is_some_and(|links| links.member_data_relay_enabled)
                    })
                });
                ui_kit::reactive_action_button(
                    move || {
                        if enabled.get() {
                            "成员数据中继已开启 · 关闭"
                        } else {
                            "成员数据中继已关闭 · 开启"
                        }
                    },
                    ButtonVariant::Secondary,
                    move || {
                        ui.send(node::Action::MemberDataRelayEnabled(
                            !enabled.get_untracked(),
                        ))
                    },
                    p,
                )
                .h(px(crate::ui_kit::control_height(29.0)))
                .px(px(11.0))
                .rounded(px(ui_kit::RADIUS_SM))
                .text_size(px(12.5))
            },
        ));
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        let header = ui_kit::page_header(
            "链路信息",
            Some("实时路径探测与吞吐诊断".to_owned()),
            Some(relay_toggle_btn),
            p,
        );
        #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
        let header = ui_kit::page_header("链路信息", Some("实时路径与 Ping".to_owned()), None, p);
        view()
            .gap_3()
            .child(header.sticky().top(px(0.0)).mt(px(-18.0)).mx(move || {
                px(if ui.devices_home.width.get() < 780.0 {
                    -14.0
                } else {
                    -28.0
                })
            }))
            .child(when(
                move || log_notice.with(Option::is_some),
                move || text(move || log_notice.get().unwrap_or_default()),
            ))
            .child(when(
                move || relay_availability.get() == Some(false),
                move || text("本机资源设置已关闭成员数据中继。"),
            ))
            .child(when(
                move || has_no_peers.get(),
                move || text("当前网络还没有其他已准入设备。"),
            ))
            .child(each(
                peer_keys,
                |key| (format!("{:?}", key.0), key.1),
                move |key, _| self.row(ui, key.get_untracked()),
            ))
            .into_element()
    }

    fn row(self, ui: Ui, (network, peer): (NetworkId, NodeId)) -> AnyElement {
        let palette = ui_kit::palette(false);
        let peer_id = peer.to_string();
        let has_session = computed(move || {
            ui.state.with(|state| {
                state
                    .links
                    .peer_link(network, peer)
                    .is_some_and(|link| link.session.is_some())
            })
        });
        let running = computed(move || {
            ui.state.with(|state| {
                state
                    .links
                    .pings
                    .get(&peer)
                    .is_some_and(|ping| ping.active_run.is_some())
            })
        });
        let expanded = computed(move || self.expanded.get() == Some((network, peer)));
        let path_ids = computed(move || {
            ui.state.with(|state| {
                state
                    .links
                    .peer_link(network, peer)
                    .and_then(|link| link.session.as_ref())
                    .map(|session| {
                        session
                            .paths
                            .iter()
                            .map(|path| path.id.clone())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            })
        });
        let has_ping_line = computed(move || {
            ui.state.with(|state| {
                state
                    .links
                    .pings
                    .get(&peer)
                    .is_some_and(|ping| ping.last.is_some() || ping.active_run.is_some())
            })
        });

        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        let probing = computed(move || ui.state.with(|state| state.links.throughput_running(peer)));
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        let has_probe_line = computed(move || {
            ui.state
                .with(|state| state.links.throughput.contains_key(&peer))
        });

        let actions = view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .child(
                ui_kit::reactive_action_button(
                    move || if running.get() { "停止 Ping" } else { "Ping" },
                    ButtonVariant::Secondary,
                    move || {
                        if running.get_untracked() {
                            send_probe(ui, network, peer, node::Action::StopPing);
                        } else {
                            send_probe(ui, network, peer, node::Action::StartPing);
                        }
                    },
                    palette,
                )
                .h(px(crate::ui_kit::control_height(25.0)))
                .px(px(8.0))
                .rounded(px(ui_kit::RADIUS_SM))
                .text_size(px(11.5)),
            );

        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        let actions = [
            LinkThroughputMode::Channel1,
            LinkThroughputMode::Channel4,
            LinkThroughputMode::RawTcp1,
            LinkThroughputMode::RawTcp4,
        ]
        .into_iter()
        .fold(actions, |actions, mode| {
            actions.child(
                ui_kit::action_button_xs(
                    throughput_label(mode),
                    ButtonVariant::Secondary,
                    palette,
                    move || {
                        send_probe(ui, network, peer, |network, peer| {
                            node::Action::StartThroughput(network, peer, mode)
                        })
                    },
                )
                .disabled(move || probing.get()),
            )
        })
        .child(when(
            move || probing.get(),
            move || {
                ui_kit::action_button_xs(
                    "停止测速",
                    ButtonVariant::Danger,
                    palette,
                    move || send_probe(ui, network, peer, node::Action::StopThroughput),
                )
            },
        ));

        let header = view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        text(move || ui.state.with(|state| peer_label(&state.devices, &peer_id)))
                            .text_size(px(14.5))
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(dynamic(move || {
                        ui_kit::badge(
                            if has_session.get() {
                                "会话已建立"
                            } else {
                                "当前无连接"
                            },
                            if has_session.get() {
                                Tone::Green
                            } else {
                                Tone::Neutral
                            },
                            palette,
                        )
                    })),
            )
            .child(when(
                move || has_session.get(),
                move || {
                    ui_kit::reactive_action_button(
                        move || {
                            if expanded.get() {
                                "收起路径"
                            } else {
                                "展开路径"
                            }
                        },
                        ButtonVariant::Soft,
                        move || {
                            let current = self.expanded.get_untracked() == Some((network, peer));
                            self.expanded
                                .set(if current { None } else { Some((network, peer)) });
                        },
                        palette,
                    )
                    .h(px(crate::ui_kit::control_height(25.0)))
                    .px(px(8.0))
                    .rounded(px(ui_kit::RADIUS_SM))
                    .text_size(px(11.5))
                },
            ));
        ui_kit::card(palette)
            .p(px(0.0))
            .gap(px(0.0))
            .overflow_hidden()
            .child(
                view()
                    .p(px(14.0))
                    .gap(px(8.0))
                    .child(header)
                    .child(
                        text(move || {
                            ui.state.with(|state| {
                                peer_session_summary(state, network, peer, ui.developer_debug.get())
                            })
                        })
                        .text_size(px(12.0))
                        .text_color(palette.text_2),
                    )
                    .child(actions),
            )
            .child(when(
                move || {
                    #[cfg(any(windows, test, not(feature = "host-runtime")))]
                    if has_probe_line.get() {
                        return true;
                    }
                    (expanded.get() && has_session.get() && path_ids.with(|ids| !ids.is_empty()))
                        || has_ping_line.get()
                },
                move || {
                    let details = view()
                        .bg(palette.bg_canvas)
                        .border_t_1()
                        .border_color(palette.border)
                        .px(px(14.0))
                        .py(px(8.0))
                        .gap(px(4.0))
                        .text_size(px(11.5))
                        .text_color(palette.text_2)
                        .child(when(
                            move || expanded.get() && has_session.get(),
                            move || {
                                each(path_ids, String::clone, move |path_id, _| {
                                    let id = path_id.get_untracked();
                                    text(move || {
                                        ui.state.with(|state| {
                                            peer_path_line(
                                                state,
                                                network,
                                                peer,
                                                &id,
                                                ui.developer_debug.get(),
                                            )
                                        })
                                    })
                                })
                            },
                        ))
                        .child(when(
                            move || has_ping_line.get(),
                            move || {
                                text(move || ui.state.with(|state| peer_ping_line(state, peer)))
                            },
                        ));
                    #[cfg(any(windows, test, not(feature = "host-runtime")))]
                    let details = details.child(when(
                        move || has_probe_line.get(),
                        move || {
                            text(move || ui.state.with(|state| throughput_line(&state.links, peer)))
                        },
                    ));
                    details
                },
            ))
            .into_element()
    }
}

/// Render one peer's live link and probe controls, selected by full node ID.
/// The caller should keep this element mounted while its detail view is open.
pub fn peer_links_view(ui: Ui, peer_id: String) -> AnyElement {
    let panel = Panel::new();
    let keys = computed(move || {
        ui.state.with(|state| {
            state
                .links
                .current
                .as_ref()
                .map(|links| {
                    links
                        .peers
                        .iter()
                        .filter(|row| row.peer.to_string() == peer_id)
                        .map(|row| (links.network, row.peer))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
    });
    view()
        .gap_3()
        .child(each(
            keys,
            |key| (format!("{:?}", key.0), key.1),
            move |key, _| panel.row(ui, key.get_untracked()),
        ))
        .into_element()
}

fn peer_session_summary(
    state: &node::Snapshot,
    network: NetworkId,
    peer: NodeId,
    debug: bool,
) -> String {
    let Some(session) = state
        .links
        .peer_link(network, peer)
        .and_then(|link| link.session.as_ref())
    else {
        return if debug {
            "0 条会话 · 0 条数据路径 · 当前无连接".into()
        } else {
            "尚未连接，可通过 Ping 检查连接。".into()
        };
    };
    let selected = session.paths.iter().find(|path| path.selected).map_or_else(
        || "当前未选中数据路径".to_owned(),
        |path| {
            let label = path_label(path, &state.devices, debug);
            if let Some(rtt_us) = path.rtt_us {
                format!("当前选中{label} · RTT {}", format_rtt_us(rtt_us))
            } else {
                format!("当前选中{label}")
            }
        },
    );
    if debug {
        format!("1 条会话 · {} 条数据路径 · {selected}", session.paths.len())
    } else {
        selected
    }
}

fn peer_path_line(
    state: &node::Snapshot,
    network: NetworkId,
    peer: NodeId,
    path_id: &str,
    debug: bool,
) -> String {
    let Some(path) = state
        .links
        .peer_link(network, peer)
        .and_then(|link| link.session.as_ref())
        .and_then(|session| session.paths.iter().find(|path| path.id == path_id))
    else {
        return String::new();
    };
    let selected = if path.selected { " · 已选中" } else { "" };
    let kind = path_label(path, &state.devices, debug);
    let rtt = path_rtt_label(path.rtt_us);
    if !debug {
        return format!("{kind}{selected} · RTT {rtt}");
    }
    let lost = format_lost_packets(path.lost_packets);
    format!(
        "路径 {} · {kind}{selected} · RTT {rtt} · 累计丢包 {lost}",
        path.id
    )
}

fn peer_ping_line(state: &node::Snapshot, peer: NodeId) -> String {
    let ping = state.links.pings.get(&peer);
    if let Some(Ping {
        control_error: Some(reason),
        last,
        connection,
        ..
    }) = ping
    {
        let last = last
            .as_ref()
            .map(|p| format!(" · 上次实测：{}", ping_message(p, connection)))
            .unwrap_or_default();
        return format!("Ping 控制请求未确认：{reason}{last}");
    }
    match ping {
        Some(Ping {
            last: Some(result),
            connection,
            ..
        }) => ping_message(result, connection),
        Some(Ping {
            active_run: Some(_),
            last: None,
            ..
        }) => "Ping 进行中…".into(),
        _ => String::new(),
    }
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
fn throughput_label(mode: LinkThroughputMode) -> &'static str {
    match mode {
        LinkThroughputMode::Channel1 => "通道 1流",
        LinkThroughputMode::Channel4 => "通道 4流",
        LinkThroughputMode::RawTcp1 => "裸TCP 1流",
        LinkThroughputMode::RawTcp4 => "裸TCP 4流",
    }
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
fn throughput_path_tag(kind: Option<MemberPathKind>) -> &'static str {
    match kind {
        Some(MemberPathKind::Direct) => "直连",
        Some(MemberPathKind::Relay) => "中继",
        None => "待定",
    }
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
fn format_throughput_detail(
    mb_per_sec: f64,
    mbps: f64,
    elapsed_ms: u64,
    bytes: u64,
    observation: Option<ThroughputObservation>,
) -> String {
    let received = if bytes < 1_000_000 {
        format!("{bytes} B")
    } else {
        format!("{:.1} MB", bytes as f64 / 1_000_000.0)
    };
    let rate = format!(
        "{mb_per_sec:.1} MB/s ({mbps:.1} Mb/s) · {:.1}s · {received}",
        elapsed_ms as f64 / 1000.0,
    );
    match observation {
        None => rate,
        Some(ThroughputObservation::RawTcp) => format!("{rate} · TCP 直连基线"),
        Some(ThroughputObservation::MemberChannel {
            path_kind,
            rtt_us,
            lost_packets_delta,
            congestion_events_delta,
            path_switches,
            current_consecutive_pto,
            peak_consecutive_pto,
        }) => {
            let path = throughput_path_tag(path_kind);
            let rtt = rtt_us.map_or_else(|| "—".into(), format_rtt_us);
            let delta = |n: Option<u64>| n.map_or_else(|| "—".to_owned(), |n| format!("+{n}"));
            let gauge = |n: Option<u32>| n.map_or_else(|| "—".to_owned(), |n| n.to_string());
            format!(
                "{rate} · QUIC 会话（{path}） · RTT {rtt} · 丢包 {} · 拥塞 {} · 切路 {path_switches} 次 · 连续 PTO {}（峰值 {}）",
                delta(lost_packets_delta),
                delta(congestion_events_delta),
                gauge(current_consecutive_pto),
                gauge(peak_consecutive_pto),
            )
        }
    }
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
fn format_sample_detail(sample: &ThroughputSampleDto) -> String {
    format_throughput_detail(
        sample.mb_per_sec,
        sample.mbps,
        sample.elapsed_ms,
        sample.total_bytes,
        Some(sample.observation),
    )
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
fn throughput_line(state: &Snapshot, peer: NodeId) -> String {
    use LinkThroughputFailureDto as Failure;
    match state.throughput.get(&peer) {
        Some(Throughput::Running {
            mode,
            stopping: true,
            ..
        }) => format!("正在停止测速({})…", throughput_label(*mode)),
        Some(Throughput::Running {
            mode, latest: None, ..
        }) => format!("测速中({})…", throughput_label(*mode)),
        Some(Throughput::Running {
            mode,
            latest: Some(sample),
            ..
        }) => format!(
            "测速中({})：{}",
            throughput_label(*mode),
            format_sample_detail(sample)
        ),
        Some(Throughput::Stopped {
            mode,
            latest,
            interrupted,
        }) => {
            let status = if *interrupted {
                "已中断"
            } else {
                "已停止"
            };
            let detail = latest
                .as_ref()
                .map(|sample| {
                    format!(
                        " · {} · 最后采样 · 最终汇总未确认",
                        format_sample_detail(sample)
                    )
                })
                .unwrap_or_else(|| " · 无实收样本".into());
            format!("测速({}){status}{detail}", throughput_label(*mode))
        }
        Some(Throughput::Finished(result)) => {
            use miocube_types::host_ipc::ThroughputProvenance::*;
            let label = throughput_label(result.mode);
            let source = match result.provenance {
                NoSample => "无实收样本",
                LastTick => "最后采样 · 最终汇总未确认",
                ConfirmedSummary => "最终汇总已确认",
            };
            let stop_suffix = match result.stop_reason {
                LinkThroughputStopReasonDto::SafetyCapReached => " · 达 5 分钟上限",
                LinkThroughputStopReasonDto::ManualStop => " · 已手动停止",
                LinkThroughputStopReasonDto::Completed | LinkThroughputStopReasonDto::Failed => "",
            };
            if let Some(failure) = result.failure {
                let reason = result
                    .detail
                    .as_deref()
                    .filter(|d| !d.trim().is_empty())
                    .map(sanitize_diagnostic_text)
                    .unwrap_or_else(|| {
                        match failure {
                            Failure::Busy => "此对端已有测速正在运行",
                            Failure::NotConnected => "成员会话不可用或已断开",
                            Failure::TcpUnreachable => {
                                "无法建立裸 TCP 直连；请检查对端防火墙和网络"
                            }
                            Failure::PeerUnavailable => "对端未响应测速；请确认两端均已更新",
                            Failure::TimedOut => "等待测速结果超时",
                        }
                        .to_owned()
                    });
                format!("测速({label})失败：{reason}{stop_suffix} · {source}")
            } else if result.provenance == NoSample {
                format!("测速({label})：{source}{stop_suffix}")
            } else {
                let detail = format_throughput_detail(
                    result.mb_per_sec,
                    result.mbps,
                    result.elapsed_ms,
                    result.bytes,
                    result.observation,
                );
                format!("测速({label})：{detail}{stop_suffix} · {source}")
            }
        }
        None => String::new(),
    }
}

fn address_scope_label(scope: &str, debug: bool) -> &'static str {
    match (scope, debug) {
        ("private-lan", true) => "内网（private-lan）",
        ("public", true) => "公网（public）",
        ("overlay", true) => "虚拟隧道（overlay）",
        ("private-lan", false) => "内网",
        ("public", false) => "公网",
        ("overlay", false) => "虚拟隧道",
        _ => "未知",
    }
}

fn path_label(path: &MemberLinkPathDto, devices: &[node::Device], debug: bool) -> String {
    if let Some(via) = path.relay_via {
        return format!("经 {} 中继", peer_label(devices, &via.to_string()));
    }
    let scope = path.address_scope.as_deref();
    match path.kind {
        MemberPathKind::Direct => match scope {
            Some(scope) => format!("直连 · {}", address_scope_label(scope, debug)),
            None => "直连".into(),
        },
        MemberPathKind::Relay => "中继".into(),
    }
}

fn path_rtt_label(sample_us: Option<u64>) -> String {
    sample_us.map_or_else(|| "—".into(), format_rtt_us)
}

fn format_rtt_us(us: u64) -> String {
    format!("{:.1} ms", us as f64 / 1000.0)
}

fn format_lost_packets(lost: Option<u64>) -> String {
    lost.map_or_else(|| "—".into(), |packets| format!("{packets} 包"))
}

fn ping_stage_label(stage: MemberPingStageDto) -> &'static str {
    match stage {
        MemberPingStageDto::Ready => "检查节点",
        MemberPingStageDto::Connect => "取得会话",
        MemberPingStageDto::OpenStream => "打开业务流",
        MemberPingStageDto::Send => "发送请求",
        MemberPingStageDto::Response => "等待响应",
    }
}

fn ping_times(result: &MemberPingDto) -> (Duration, Option<Duration>) {
    (
        Duration::from_micros(result.total_time_us),
        result.response_time_us.map(Duration::from_micros),
    )
}

#[cfg(feature = "host-runtime")]
fn acquisition_label(result: &MemberPing) -> &'static str {
    match result.acquisition {
        Some(MemberAcquisition::Reused) => " · 复用会话",
        Some(MemberAcquisition::Joined { .. } | MemberAcquisition::Started { .. }) => {
            if result.session_id.is_some() {
                " · 新建会话"
            } else {
                " · 尝试新建会话"
            }
        }
        None => "",
    }
}

fn ping_message(result: &MemberPingDto, connection: &str) -> String {
    let (total, response) = ping_times(result);
    let total = milliseconds(total);
    let request = result.request_id;
    if let Some(failure) = &result.failure {
        let stage = ping_stage_label(failure.stage);
        let reason = sanitize_diagnostic_text(&failure.reason);
        format!("Ping #{request} 失败{connection} · 总耗时 {total} · {stage} · {reason}")
    } else {
        let response = response.map_or_else(|| "—".into(), milliseconds);
        format!("Ping #{request} 成功{connection} · 总耗时 {total} · 响应 {response}")
    }
}

fn milliseconds(duration: Duration) -> String {
    format!("{:.1} ms", duration.as_secs_f64() * 1000.0)
}

#[cfg(all(test, feature = "host-runtime"))]
pub(crate) mod tests {
    use super::*;
    use miocube_native::native_client::{
        MemberLink, MemberLinkPath, MemberLinkSession, MemberPathQuality, MemberPingFailure,
        MemberPingStage,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub(crate) fn test_peer(index: usize) -> EndpointId {
        const KEYS: &[&str] = &[
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
            "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
        ];
        KEYS[index % KEYS.len()]
            .parse()
            .expect("valid RFC 8032 Ed25519 endpoint id")
    }

    pub(crate) fn test_network(index: usize) -> NetworkAnchor {
        let root = test_peer(index).to_string();
        let genesis = format!("{:064x}", index + 1);
        serde_json::from_value(serde_json::json!({
            "root": root,
            "genesis": genesis,
        }))
        .expect("valid test NetworkAnchor")
    }

    fn make_links(
        network: NetworkAnchor,
        peer: EndpointId,
        session: Option<MemberLinkSession>,
    ) -> MemberLinks {
        MemberLinks {
            network,
            peers: vec![MemberLink {
                peer,
                display_name: Some("Peer-B".into()),
                session,
            }],
            member_data_relay_enabled: true,
            member_data_relay_available: true,
        }
    }

    fn make_session(kind: MemberPathKind, rtt_us: u64, lost: u64) -> MemberLinkSession {
        MemberLinkSession {
            id: Some("sess-1".into()),
            paths: vec![MemberLinkPath {
                id: "p1".into(),
                kind,
                selected: true,
                address_scope: None,
                relay_via: None,
                quality: MemberPathQuality {
                    rtt_us: Some(rtt_us),
                    lost_packets: Some(lost),
                },
            }],
        }
    }

    fn make_ping_ok(network: NetworkAnchor, request_id: usize, rtt_ms: u64) -> MemberPing {
        MemberPing {
            request_id,
            network,
            session_id: Some("sess-1".into()),
            acquisition: Some(MemberAcquisition::Reused),
            total_time: Duration::from_millis(rtt_ms + 2),
            response_time: Some(Duration::from_millis(rtt_ms)),
            failure: None,
        }
    }

    fn make_ping_err(network: NetworkAnchor, request_id: usize, reason: &str) -> MemberPing {
        MemberPing {
            request_id,
            network,
            session_id: None,
            acquisition: Some(MemberAcquisition::Started {
                local_attempt_id: Some(1),
            }),
            total_time: Duration::from_millis(55),
            response_time: None,
            failure: Some(MemberPingFailure {
                stage: MemberPingStage::Response,
                reason: reason.into(),
            }),
        }
    }

    #[test]
    fn apply_ping_round_updates_current_links_and_last_ping_atomically() {
        let network = test_network(1);
        let peer = test_peer(2);
        let mut snapshot = Snapshot::default();
        snapshot.refresh(1, Some(make_links(network, peer, None)));
        snapshot.pings.insert(
            node_id(peer),
            Ping {
                active_run: Some(7),
                last: None,
                connection: "",
                error_seq: None,
                sample: None,
                control_error: None,
            },
        );

        let relay_links = make_links(
            network,
            peer,
            Some(make_session(MemberPathKind::Relay, 42_500, 1)),
        );
        let ping1 = make_ping_ok(network, 1, 41);
        assert!(snapshot.apply_ping_round(
            network,
            peer,
            7,
            ping1.clone(),
            2,
            Some(relay_links.clone())
        ));
        assert_eq!(snapshot.current, Some(MemberLinksDto::from(&relay_links)));
        assert_eq!(
            snapshot
                .pings
                .get(&node_id(peer))
                .and_then(|p| p.last.clone()),
            Some(MemberPingDto::from(&ping1))
        );

        // Second round switches to direct path and updates RTT/loss immediately.
        let direct_links = make_links(
            network,
            peer,
            Some(make_session(MemberPathKind::Direct, 3_400, 1)),
        );
        let ping2 = make_ping_ok(network, 2, 3);
        assert!(snapshot.apply_ping_round(
            network,
            peer,
            7,
            ping2.clone(),
            3,
            Some(direct_links.clone())
        ));
        assert_eq!(snapshot.current, Some(MemberLinksDto::from(&direct_links)));
        assert_eq!(
            snapshot
                .pings
                .get(&node_id(peer))
                .and_then(|p| p.last.clone()),
            Some(MemberPingDto::from(&ping2))
        );
    }

    #[test]
    fn apply_ping_round_updates_links_even_on_failure_and_ignores_stopped_run() {
        let network = test_network(3);
        let peer = test_peer(4);
        let mut snapshot = Snapshot::default();
        let initial_links = make_links(
            network,
            peer,
            Some(make_session(MemberPathKind::Direct, 5_000, 0)),
        );
        snapshot.refresh(1, Some(initial_links));
        snapshot.pings.insert(
            node_id(peer),
            Ping {
                active_run: Some(9),
                last: None,
                connection: "",
                error_seq: None,
                sample: None,
                control_error: None,
            },
        );

        let degraded_links = make_links(network, peer, None);
        let err_ping = make_ping_err(network, 1, "timeout waiting for pong");
        assert!(snapshot.apply_ping_round(
            network,
            peer,
            9,
            err_ping.clone(),
            2,
            Some(degraded_links.clone())
        ));
        assert_eq!(
            snapshot.current,
            Some(MemberLinksDto::from(&degraded_links))
        );
        assert_eq!(
            snapshot
                .pings
                .get(&node_id(peer))
                .and_then(|p| p.last.clone()),
            Some(MemberPingDto::from(&err_ping))
        );

        // Simulate user clicking Stop: active_run cleared, late probe must not overwrite last or current.
        snapshot.pings.get_mut(&node_id(peer)).unwrap().active_run = None;
        let stale_links = make_links(
            network,
            peer,
            Some(make_session(MemberPathKind::Relay, 99_000, 5)),
        );
        let late_ping = make_ping_ok(network, 2, 99);
        assert!(!snapshot.apply_ping_round(network, peer, 9, late_ping, 3, Some(stale_links)));
        assert_eq!(
            snapshot
                .pings
                .get(&node_id(peer))
                .and_then(|p| p.last.clone()),
            Some(MemberPingDto::from(&err_ping))
        );
        assert!(
            snapshot.current.as_ref().unwrap().peers[0]
                .session
                .is_none()
        );
    }

    #[test]
    fn ping_rpc_failure_preserves_healthy_links_and_other_peers_probes() {
        let network = test_network(0);
        let peer = test_peer(1);
        let other = test_peer(2);
        let mut current = make_links(
            network,
            peer,
            Some(make_session(MemberPathKind::Direct, 4_000, 0)),
        );
        current.peers.extend(make_links(network, other, None).peers);
        let mut view = Snapshot::default();
        view.refresh(1, Some(current.clone()));
        view.set_test_ping_running(peer, 3);
        assert!(view.begin_throughput(network, other, 4, LinkThroughputMode::Channel1));

        view.ping_control_error(peer, "control request timed out".into());
        assert!(view.pings[&node_id(peer)].last.is_none());
        assert!(view.pings[&node_id(peer)].control_error.is_some());
        assert_eq!(view.current, Some(MemberLinksDto::from(&current)));
        assert_eq!(view.current_seq, 1);
        assert_eq!(view.throughput_run_id(node_id(other)), Some(4));
        view.refresh(4, Some(current.clone()));
        let completed = make_ping_ok(network, 1, 5);
        assert!(view.apply_ping_round(
            network,
            peer,
            3,
            completed.clone(),
            3,
            Some(make_links(network, peer, None))
        ));
        assert!(view.apply_ping_round(
            network,
            peer,
            3,
            make_ping_err(network, 2, "stale"),
            2,
            None
        ));
        assert_eq!(
            view.pings[&node_id(peer)].last.as_ref(),
            Some(&MemberPingDto::from(&completed))
        );
        assert!(view.pings[&node_id(peer)].control_error.is_none());
        assert_eq!(view.current, Some(MemberLinksDto::from(&current)));
    }

    #[test]
    fn manual_stop_keeps_receiver_evidence_separate_from_the_stop_reason() {
        use miocube_types::host_ipc::ThroughputProvenance::*;
        let peer = node_id(test_peer(1));
        let mut state = Snapshot::default();
        for (provenance, label) in [
            (LastTick, "最后采样 · 最终汇总未确认"),
            (ConfirmedSummary, "最终汇总已确认"),
            (NoSample, "无实收样本"),
        ] {
            state.throughput.insert(
                peer,
                Throughput::Finished(ThroughputResultDto {
                    provenance,
                    mode: LinkThroughputMode::Channel1,
                    streams: 1,
                    bytes: 0,
                    elapsed_ms: 0,
                    mb_per_sec: 0.0,
                    mbps: 0.0,
                    observation: None,
                    stop_reason: LinkThroughputStopReasonDto::ManualStop,
                    failure: None,
                    detail: None,
                }),
            );
            let line = throughput_line(&state, peer);
            assert!(line.contains(label) && line.contains("已手动停止") && !line.contains("失败"));
        }
    }

    #[tokio::test]
    async fn standalone_stop_before_first_poll_keeps_the_ui_slot_until_finish() {
        use miocube_native::resources::{ResourceConfig, ResourceTable};

        let base =
            std::env::temp_dir().join(format!("miocube-stop-before-poll-{}", std::process::id()));
        std::fs::create_dir(&base).unwrap();
        let client = NativeClient::create_with_resources(
            base.join("node"),
            std::net::Ipv4Addr::LOCALHOST,
            ResourceConfig::with_defaults(ResourceTable {
                revision: 2,
                resources: Vec::new(),
            }),
        )
        .await
        .unwrap();
        let network = test_network(0);
        let peer = test_peer(1);
        let mode = LinkThroughputMode::Channel1;
        let view = Arc::new(Mutex::new(node::Snapshot::default()));
        let mut controller = Controller::default();
        let links = make_links(network, peer, None);
        view.lock().unwrap().links.refresh(1, Some(links.clone()));

        // No yield between admission, Stop, refresh, and the second click.
        controller.start_native_throughput(view.clone(), network, peer, mode, &client);
        let first = controller.throughput_tasks[&peer].run_id;
        let old_stop = controller.throughput_tasks[&peer].stop.clone();
        assert!(matches!(
            client.reserve_link_throughput(peer, mode),
            Err(LinkThroughputFailure::Busy)
        ));
        controller.stop_throughput(&view, network, peer);
        assert!(old_stop.is_cancelled());
        controller.refresh(&mut view.lock().unwrap().links, 2, Some(links));
        controller.start_native_throughput(view.clone(), network, peer, mode, &client);
        assert_eq!(controller.throughput_tasks[&peer].run_id, first);
        assert_eq!(
            view.lock().unwrap().links.throughput_run_id(node_id(peer)),
            Some(first)
        );
        controller.tasks.join_next().await.unwrap().unwrap();
        assert!(matches!(
            view.lock().unwrap().links.throughput.get(&node_id(peer)),
            Some(Throughput::Finished(result))
                if result.stop_reason == LinkThroughputStopReasonDto::ManualStop
                    && result.bytes == 0 && result.failure.is_none()
        ));

        controller.start_native_throughput(view.clone(), network, peer, mode, &client);
        old_stop.cancel();
        let next = &controller.throughput_tasks[&peer];
        assert_ne!(next.run_id, first);
        assert!(!next.stop.is_cancelled());
        controller.stop_throughput(&view, network, peer);
        controller.tasks.join_next().await.unwrap().unwrap();
        assert!(!view.lock().unwrap().links.throughput_running(node_id(peer)));
        client.close().await.unwrap();
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn companion_latches_stop_and_settles_even_when_finish_precedes_start_reply() {
        use miocube_native::windows_service::{
            ipc::{
                ControlMessage, IPC_VERSION, WRITE_TIMEOUT, read_raw_frame,
                write_control_with_timeout, write_json_frame_with_timeout,
            },
            user_bridge::UserControlClient,
        };
        use miocube_types::host_ipc::{
            USER_CONTROL_EVENT_CAPACITY, UserControlEnvelope, UserControlEvent, UserControlRequest,
            UserControlResponse, UserControlServerMessage as Message,
        };

        let (io, mut wire) = tokio::io::duplex(16 * 1024);
        write_control_with_timeout(
            &mut wire,
            &ControlMessage::Welcome {
                service_name: "MioCubeProbe".into(),
                service_pid: std::process::id(),
                active_console_session: Some(1),
                protocol_version: IPC_VERSION,
            },
            WRITE_TIMEOUT,
        )
        .await
        .unwrap();
        let control = Arc::new(UserControlClient::connect_stream(io, 101, 1).await.unwrap());
        read_raw_frame(&mut wire).await.unwrap(); // Hello
        let network = test_network(0);
        let peer = test_peer(1);
        let mode = LinkThroughputMode::RawTcp1;
        let view = Arc::new(Mutex::new(node::Snapshot::default()));
        view.lock()
            .unwrap()
            .links
            .refresh(1, Some(make_links(network, peer, None)));
        let mut controller = Controller::default();
        let ack = |request_id| Message::Response {
            request_id,
            result: UserControlResponse::Ok,
        };
        let limit = Duration::from_secs(2);
        for early_finish in [false, true] {
            node::backend::start_ipc_throughput(
                &mut controller,
                control.clone(),
                view.clone(),
                network,
                peer,
                mode,
            );
            let token = controller.throughput_tasks[&peer].run_id;
            controller.stop_throughput(&view, network, peer);
            let frame = tokio::time::timeout(limit, read_raw_frame(&mut wire))
                .await
                .unwrap()
                .unwrap();
            let start: UserControlEnvelope = serde_json::from_slice(&frame.1).unwrap();
            assert!(matches!(
                start.request,
                UserControlRequest::StartLinkThroughput { token: id, peer: target, .. }
                    if id == token && target == peer.to_string()
            ));
            if !early_finish {
                write_json_frame_with_timeout(&mut wire, &ack(start.request_id), limit)
                    .await
                    .unwrap();
                let frame = tokio::time::timeout(limit, read_raw_frame(&mut wire))
                    .await
                    .unwrap()
                    .unwrap();
                let stop: UserControlEnvelope = serde_json::from_slice(&frame.1).unwrap();
                assert!(matches!(
                    stop.request,
                    UserControlRequest::StopLinkThroughput { token: id, peer: target }
                        if id == token && target == peer.to_string()
                ));
                write_json_frame_with_timeout(&mut wire, &ack(stop.request_id), limit)
                    .await
                    .unwrap();
            }
            assert!(view.lock().unwrap().links.throughput_running(node_id(peer)));
            let result = ThroughputResultDto {
                provenance: miocube_types::host_ipc::ThroughputProvenance::ConfirmedSummary,
                mode,
                streams: 1,
                bytes: 42_000,
                elapsed_ms: 42,
                mb_per_sec: 1.0,
                mbps: 8.0,
                observation: Some(ThroughputObservation::RawTcp),
                stop_reason: LinkThroughputStopReasonDto::ManualStop,
                failure: None,
                detail: None,
            };
            let finish = |token| Message::Event {
                event: UserControlEvent::ThroughputFinished {
                    token,
                    peer: peer.to_string(),
                    result: result.clone(),
                },
            };
            write_json_frame_with_timeout(&mut wire, &finish(token), limit)
                .await
                .unwrap();
            if early_finish {
                // Hold the consumer inside Start while the pipe reader processes
                // the finish and more than a full window of unrelated events.
                for later in 1..=USER_CONTROL_EVENT_CAPACITY + 1 {
                    write_json_frame_with_timeout(&mut wire, &finish(token + later as u64), limit)
                        .await
                        .unwrap();
                }
                write_json_frame_with_timeout(&mut wire, &ack(start.request_id), limit)
                    .await
                    .unwrap();
            }
            tokio::time::timeout(limit, controller.tasks.join_next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(matches!(
                view.lock().unwrap().links.throughput.get(&node_id(peer)),
                Some(Throughput::Finished(actual)) if *actual == result
            ));
            assert!(!control.is_closed());
        }
    }

    #[tokio::test]
    async fn control_disconnect_settles_and_cancels_the_throughput_subscription() {
        let network = test_network(0);
        let peer = test_peer(1);
        let mut controller = Controller::default();
        let mut view = Snapshot::default();
        view.refresh(1, Some(make_links(network, peer, None)));
        assert!(view.begin_throughput(network, peer, 7, LinkThroughputMode::Channel1));
        let handle = controller.tasks.spawn(std::future::pending::<()>());
        controller.throughput_tasks.insert(
            peer,
            ThroughputTask {
                run_id: 7,
                handle,
                stop: StopToken::new(),
            },
        );

        controller.disconnect_probes(&mut view);
        assert!(controller.throughput_tasks.is_empty());
        assert_eq!(view.throughput_run_id(node_id(peer)), None);
        assert!(matches!(
            view.throughput.get(&node_id(peer)),
            Some(Throughput::Stopped {
                mode: LinkThroughputMode::Channel1,
                interrupted: true,
                ..
            })
        ));
        assert!(
            controller
                .tasks
                .join_next()
                .await
                .unwrap()
                .unwrap_err()
                .is_cancelled()
        );
        assert!(view.begin_throughput(network, peer, 8, LinkThroughputMode::Channel1));
    }

    #[tokio::test]
    async fn controller_ping_refreshes_links_each_round_and_stop_cancels_wait_preserving_last() {
        let network = test_network(5);
        let peer = test_peer(6);
        let view = Arc::new(Mutex::new(node::Snapshot::default()));
        view.lock()
            .unwrap()
            .links
            .refresh(1, Some(make_links(network, peer, None)));

        let round = Arc::new(AtomicUsize::new(0));
        let round_probe = round.clone();
        let mut controller = Controller::default();
        controller.start_ping_with(
            view.clone(),
            network,
            peer,
            Duration::from_secs(60),
            move || {
                let n = round_probe.fetch_add(1, Ordering::SeqCst) + 1;
                async move {
                    let links = make_links(
                        network,
                        peer,
                        Some(make_session(MemberPathKind::Direct, 4_200, 0)),
                    );
                    let ping = make_ping_ok(network, n, 4);
                    (ping, (n + 1) as u64, Some(links))
                }
            },
        );

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if view
                    .lock()
                    .unwrap()
                    .links
                    .pings
                    .get(&node_id(peer))
                    .and_then(|p| p.last.as_ref())
                    .is_some()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("first ping round completes promptly");

        {
            let guard = view.lock().unwrap();
            let session = guard
                .links
                .peer_link(network.into(), node_id(peer))
                .and_then(|l| l.session.as_ref());
            assert!(
                session.is_some(),
                "current links must be updated immediately after ping round"
            );
            assert_eq!(session.unwrap().paths[0].rtt_us, Some(4_200));
            assert_eq!(
                guard
                    .links
                    .pings
                    .get(&node_id(peer))
                    .and_then(|p| p.last.as_ref())
                    .map(|p| p.request_id),
                Some(1)
            );
        }

        // Stop cancels the 60s wait immediately while preserving the latest ping result & links.
        controller.stop_ping(&view, network, peer);
        let started_shutdown = Instant::now();
        controller.tasks.shutdown().await;
        assert!(
            started_shutdown.elapsed() < Duration::from_secs(1),
            "stop_ping must abort pending interval wait immediately"
        );
        let guard = view.lock().unwrap();
        let ping = guard
            .links
            .pings
            .get(&node_id(peer))
            .expect("ping entry retained");
        assert!(ping.active_run.is_none());
        assert_eq!(ping.last.as_ref().map(|p| p.request_id), Some(1));
        assert!(
            guard
                .links
                .peer_link(network.into(), node_id(peer))
                .and_then(|l| l.session.as_ref())
                .is_some()
        );
    }

    #[test]
    fn ping_message_redacts_inline_and_spaced_secrets() {
        let network = test_network(0);
        let ping = make_ping_err(
            network,
            7,
            "dial failed token: spaced_secret Authorization: Bearer shorttok miocube://invite/LEAK",
        );
        let rendered = ping_message(&MemberPingDto::from(&ping), acquisition_label(&ping));
        for forbidden in ["spaced_secret", "shorttok", "LEAK", "miocube://invite/"] {
            assert!(
                !rendered.contains(forbidden),
                "secret `{forbidden}` leaked in `{rendered}`"
            );
        }
        assert!(rendered.contains("token: [已隐藏]"));
        assert!(rendered.contains("Authorization: [已隐藏]"));
        assert!(rendered.contains("[已隐藏链接]"));
    }

    #[test]
    fn route_change_keeps_old_ping_only_as_a_business_probe() {
        let network = test_network(0);
        let peer = test_peer(1);
        let id = node_id(peer);
        let view = Mutex::new(node::Snapshot {
            devices: vec![node::Device {
                id: peer.to_string(),
                display_name: Some("远端".into()),
                own: false,
                administrator: false,
            }],
            ..Default::default()
        });
        {
            let mut state = view.lock().unwrap();
            state.links.refresh(
                1,
                Some(make_links(
                    network,
                    peer,
                    Some(make_session(MemberPathKind::Relay, 50_000, 0)),
                )),
            );
            state.links.set_test_ping_running(peer, 1);
            assert!(state.links.apply_ping_round(
                network,
                peer,
                1,
                make_ping_ok(network, 1, 45),
                2,
                None
            ));
        }
        Controller::default().stop_ping(&view, network, peer);
        let mut state = view.lock().unwrap();

        for (seq, sample, expected_rtt) in [(3, None, "RTT —"), (4, Some(2_500), "RTT 2.5 ms")] {
            let mut direct = make_session(MemberPathKind::Direct, 0, 0);
            direct.paths[0].quality.rtt_us = sample;
            state
                .links
                .refresh(seq, Some(make_links(network, peer, Some(direct))));
            assert!(peer_path_line(&state, network.into(), id, "p1", false).contains(expected_rtt));
            let summary = diagnostics::Summary::from_snapshot(&state);
            assert!(summary.link_line().contains(expected_rtt));
            let copied = summary.to_clipboard_text();
            assert!(copied.contains(expected_rtt));
            assert!(copied.contains("响应 45.0 ms"));
            assert!(!copied.contains("RTT 45.0 ms"));
            assert!(peer_ping_line(&state, id).contains("响应 45.0 ms"));
        }
        state
            .links
            .refresh(5, Some(make_links(network, peer, None)));
        let diag = state.links.diagnostic(&state.devices);
        assert!(diag.link_line.contains("当前无连接"));
        assert!(diag.peer_lines[0].contains("响应 45.0 ms"));
        assert!(!diag.peer_lines[0].contains("RTT"));
    }

    #[test]
    fn multi_peer_diagnostic_binds_route_rtt_and_selected_loss_per_peer() {
        let network = test_network(0);
        let peer_a = test_peer(1);
        let peer_b = test_peer(2);
        let devices = vec![
            node::Device {
                id: peer_a.to_string(),
                display_name: Some("Alpha".into()),
                own: false,
                administrator: false,
            },
            node::Device {
                id: peer_b.to_string(),
                display_name: Some("Beta".into()),
                own: false,
                administrator: false,
            },
        ];

        // Peer A has direct selected path with no path RTT yet and 0 selected drops (inactive relay has 7 drops).
        // Peer B has relay selected path with 45.0 ms RTT, 2 drops, AND a fast 9 ms Ping RTT.
        let mut snapshot = Snapshot::default();
        snapshot.refresh(
            1,
            Some(MemberLinks {
                network,
                peers: vec![
                    MemberLink {
                        peer: peer_a,
                        display_name: Some("Alpha".into()),
                        session: Some(MemberLinkSession {
                            id: Some("sess-a".into()),
                            paths: vec![
                                MemberLinkPath {
                                    id: "a-relay".into(),
                                    kind: MemberPathKind::Relay,
                                    selected: false,
                                    address_scope: None,
                                    relay_via: None,
                                    quality: MemberPathQuality {
                                        rtt_us: Some(80_000),
                                        lost_packets: Some(7),
                                    },
                                },
                                MemberLinkPath {
                                    id: "a-direct".into(),
                                    kind: MemberPathKind::Direct,
                                    selected: true,
                                    address_scope: None,
                                    relay_via: None,
                                    quality: MemberPathQuality {
                                        rtt_us: None,
                                        lost_packets: Some(0),
                                    },
                                },
                            ],
                        }),
                    },
                    MemberLink {
                        peer: peer_b,
                        display_name: Some("Beta".into()),
                        session: Some(make_session(MemberPathKind::Relay, 45_000, 2)),
                    },
                ],
                member_data_relay_enabled: true,
                member_data_relay_available: true,
            }),
        );
        snapshot.set_test_ping_running(peer_b, 1);
        assert!(snapshot.apply_ping_round(
            network,
            peer_b,
            1,
            make_ping_ok(network, 1, 9),
            2,
            None
        ));

        let diag = snapshot.diagnostic(&devices);
        assert!(
            diag.link_line.contains("会话 2/2"),
            "unexpected link_line: {}",
            diag.link_line
        );
        // Peer A must stay RTT — and 0 包 (neither Peer B's 9 ms Ping RTT nor inactive relay's 7 drops).
        assert!(
            diag.link_line.contains("直连, RTT —, 丢包 0 包"),
            "peer A contaminated in link_line: {}",
            diag.link_line
        );
        assert!(
            diag.link_line.contains("中继, RTT 45.0 ms, 丢包 2 包"),
            "peer B missing or wrong in link_line: {}",
            diag.link_line
        );
        assert!(!diag.link_line.contains("9.0 ms"));
        assert!(!diag.link_line.contains("7 包"));
    }

    #[test]
    fn latest_error_tracks_recency_and_clears_when_ping_recovers() {
        let network = test_network(0);
        let peer = test_peer(1);
        let mut node_state = node::Snapshot::default();
        let links = make_links(
            network,
            peer,
            Some(make_session(MemberPathKind::Direct, 2_500, 0)),
        );
        node_state.links.refresh(1, Some(links.clone()));
        node_state.links.set_test_ping_running(peer, 1);

        // 1. Ping fails, then user stops Ping.
        assert!(node_state.links.apply_ping_round(
            network,
            peer,
            1,
            make_ping_err(network, 1, "first ping failure"),
            2,
            Some(links.clone()),
        ));
        node_state.links.stop_test_ping(peer);
        let summary1 = diagnostics::Summary::from_snapshot(&node_state);
        assert!(
            summary1
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("first ping failure"))
        );

        // 2. A newer node error must override the older stopped failed Ping.
        node_state.last_error = diagnostics::record_error("newer file permission denied");
        let summary2 = diagnostics::Summary::from_snapshot(&node_state);
        assert_eq!(
            summary2.last_error.as_deref(),
            Some("newer file permission denied")
        );

        // 3. Clearing node error falls back to retained ping error until a fresh Ping succeeds.
        node_state.last_error = None;
        node_state.links.set_test_ping_running(peer, 2);
        assert!(node_state.links.apply_ping_round(
            network,
            peer,
            2,
            make_ping_ok(network, 2, 3),
            3,
            Some(links),
        ));
        let summary3 = diagnostics::Summary::from_snapshot(&node_state);
        assert_eq!(summary3.last_error, None);
    }
}

#[cfg(test)]
#[test]
fn path_label_preserves_unknown_wire_scopes_without_exposing_raw_text() {
    let mut path = MemberLinkPathDto {
        id: "p".into(),
        kind: MemberPathKind::Direct,
        selected: true,
        address_scope: None,
        relay_via: None,
        rtt_us: None,
        lost_packets: None,
    };
    assert_eq!(path_label(&path, &[], false), "直连");
    for (scope, label, debug) in [
        ("private-lan", "直连 · 内网", "直连 · 内网（private-lan）"),
        ("public", "直连 · 公网", "直连 · 公网（public）"),
        ("overlay", "直连 · 虚拟隧道", "直连 · 虚拟隧道（overlay）"),
        ("future-scope", "直连 · 未知", "直连 · 未知"),
    ] {
        path.address_scope = Some(scope.into());
        assert_eq!(path_label(&path, &[], false), label);
        assert_eq!(path_label(&path, &[], true), debug);
    }
}

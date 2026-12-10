use std::{collections::BTreeMap, path::PathBuf, time::Duration};

#[cfg(feature = "host-runtime")]
use std::{
    future::Future,
    io,
    path::Path,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use miocube_types::links::{LinkThroughputMode, MemberPathKind};
#[cfg(not(feature = "host-runtime"))]
use miocube_types::{
    NetworkId as NetworkAnchor, NodeId as EndpointId,
    host_ipc::{
        LinkThroughputFailureDto as LinkThroughputFailure,
        LinkThroughputStopReasonDto as LinkThroughputStopReason, MemberLinkDto as MemberLink,
        MemberLinkPathDto as MemberLinkPath, MemberLinksDto as MemberLinks,
        MemberPingDto as MemberPing, MemberPingStageDto as MemberPingStage,
        ThroughputResultDto as LinkThroughputResult, ThroughputSampleDto as LinkThroughputSample,
    },
};

#[cfg(feature = "host-runtime")]
use miopunch_native_probe::{
    management_auth::NetworkAnchor,
    native_client::{
        EndpointId, LinkLog, LinkThroughputFailure, LinkThroughputResult, LinkThroughputSample,
        LinkThroughputStopReason, MemberAcquisition, MemberLink, MemberLinkPath, MemberLinks,
        MemberPing, MemberPingStage, NativeClient,
    },
};
use nsh_base::{button, theme};
use nsh_core::{
    element::{AnyElement, each, when},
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
    Ui, control,
    diagnostics::{DiagnosticError, LinkDiagnostic, PeerDiagnostic, sanitize_diagnostic_text},
    node, peer_label,
};

#[derive(Clone, Default, PartialEq)]
pub(crate) struct Snapshot {
    current: Option<MemberLinks>,
    current_seq: u64,
    pings: BTreeMap<EndpointId, Ping>,
    throughput: BTreeMap<EndpointId, Throughput>,
    log_path: Option<PathBuf>,
    log_error: Option<DiagnosticError>,
}

#[derive(Clone, PartialEq)]
struct Ping {
    active_run: Option<u64>,
    last: Option<MemberPing>,
    error_seq: Option<u64>,
}

#[derive(Clone, PartialEq)]
#[cfg_attr(not(feature = "host-runtime"), allow(dead_code))] // Constructed from host probe events.
enum Throughput {
    Running {
        run_id: u64,
        mode: LinkThroughputMode,
        latest: Option<LinkThroughputSample>,
    },
    Finished(LinkThroughputResult),
    Stopped {
        mode: LinkThroughputMode,
        latest: Option<LinkThroughputSample>,
        interrupted: bool,
    },
}

impl Snapshot {
    #[cfg(test)]
    pub(crate) fn from_test_parts(current: Option<MemberLinks>, log_path: Option<PathBuf>) -> Self {
        Self {
            current,
            log_path,
            ..Default::default()
        }
    }

    #[cfg(all(test, feature = "host-runtime"))]
    pub(crate) fn set_test_ping_running(&mut self, peer: EndpointId, run_id: u64) {
        self.pings.insert(
            peer,
            Ping {
                active_run: Some(run_id),
                last: None,
                error_seq: None,
            },
        );
    }

    #[cfg(all(test, feature = "host-runtime"))]
    pub(crate) fn stop_test_ping(&mut self, peer: EndpointId) {
        if let Some(ping) = self.pings.get_mut(&peer) {
            ping.active_run = None;
        }
    }

    #[cfg(feature = "host-runtime")]
    pub(crate) fn begin_throughput(
        &mut self,
        network: NetworkAnchor,
        peer: EndpointId,
        run_id: u64,
        mode: LinkThroughputMode,
    ) -> bool {
        if !self.contains(network, peer) || self.throughput_running(peer) {
            return false;
        }
        self.throughput.insert(
            peer,
            Throughput::Running {
                run_id,
                mode,
                latest: None,
            },
        );
        true
    }

    #[cfg(feature = "host-runtime")]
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
        }) = self.throughput.get_mut(&peer)
            && *active_run == run_id
        {
            *latest = Some(sample);
            return true;
        }
        false
    }

    #[cfg(feature = "host-runtime")]
    pub(crate) fn finish_throughput(
        &mut self,
        network: NetworkAnchor,
        peer: EndpointId,
        run_id: u64,
        result: LinkThroughputResult,
    ) {
        if self.contains(network, peer) && self.throughput_run_id(peer) == Some(run_id) {
            self.throughput.insert(peer, Throughput::Finished(result));
        }
    }

    #[cfg(feature = "host-runtime")]
    pub(crate) fn cancel_throughput(&mut self, network: NetworkAnchor, peer: EndpointId) -> bool {
        if self.contains(network, peer)
            && let Some(Throughput::Running { mode, latest, .. }) = self.throughput.get(&peer)
        {
            let mode = *mode;
            let latest = latest.clone();
            self.throughput.insert(
                peer,
                Throughput::Stopped {
                    mode,
                    latest,
                    interrupted: false,
                },
            );
            return true;
        }
        false
    }

    fn throughput_run_id(&self, peer: EndpointId) -> Option<u64> {
        match self.throughput.get(&peer) {
            Some(Throughput::Running { run_id, .. }) => Some(*run_id),
            _ => None,
        }
    }

    fn throughput_running(&self, peer: EndpointId) -> bool {
        self.throughput_run_id(peer).is_some()
    }

    pub(crate) fn has_log(&self) -> bool {
        self.log_path.is_some()
    }

    pub(crate) fn log_path(&self) -> Option<PathBuf> {
        self.log_path.clone()
    }

    #[cfg(feature = "host-runtime")]
    fn contains(&self, network: NetworkAnchor, peer: EndpointId) -> bool {
        self.current.as_ref().is_some_and(|links| {
            links.network == network && links.peers.iter().any(|row| row.peer == peer)
        })
    }

    fn peer_link(&self, network: NetworkAnchor, peer: EndpointId) -> Option<&MemberLink> {
        let links = self
            .current
            .as_ref()
            .filter(|links| links.network == network)?;
        links.peers.iter().find(|row| row.peer == peer)
    }

    #[cfg(feature = "host-runtime")]
    fn retain_current_probes(&mut self) {
        let current = &self.current;
        let present = |peer: &EndpointId| {
            current
                .as_ref()
                .is_some_and(|links| links.peers.iter().any(|row| row.peer == *peer))
        };
        self.pings.retain(|peer, _| present(peer));
        self.throughput.retain(|peer, _| present(peer));
    }

    #[cfg(all(test, feature = "host-runtime"))]
    pub(crate) fn current_links(&self) -> Option<&MemberLinks> {
        self.current.as_ref()
    }

    #[cfg(all(test, feature = "host-runtime"))]
    pub(crate) fn last_ping_request_id(&self, peer: &EndpointId) -> Option<usize> {
        self.pings
            .get(peer)
            .and_then(|ping| ping.last.as_ref())
            .map(|ping| ping.request_id)
    }

    #[cfg(any(test, feature = "host-runtime"))]
    pub(crate) fn set_service_log_status(
        &mut self,
        path: Option<PathBuf>,
        log_error: Option<String>,
    ) {
        self.log_path = path;
        let next_error = if self.log_path.is_some() {
            None
        } else {
            log_error
        };
        self.log_error = diagnostics::sync_error(self.log_error.as_ref(), next_error);
    }

    #[cfg(feature = "host-runtime")]
    pub(crate) fn refresh(
        &mut self,
        seq: u64,
        current: Option<MemberLinks>,
        log_error: Option<String>,
    ) {
        if seq >= self.current_seq {
            self.current_seq = seq;
            if self.current.as_ref().map(|links| links.network)
                != current.as_ref().map(|links| links.network)
            {
                self.pings.clear();
                self.throughput.clear();
            }
            self.current = current;
            self.retain_current_probes();
        }
        if log_error.is_some() {
            self.log_error = diagnostics::sync_error(self.log_error.as_ref(), log_error);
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
            .get(&peer)
            .is_some_and(|ping| ping.active_run == Some(run_id));
        if !still_running {
            return false;
        }
        if result.network != network
            || current
                .as_ref()
                .is_some_and(|links| links.network != network)
        {
            self.pings.remove(&peer);
            return false;
        }
        if let Some(current) = current.filter(|_| seq >= self.current_seq) {
            self.current_seq = seq;
            self.current = Some(current);
            self.retain_current_probes();
        }
        let Some(ping) = self
            .pings
            .get_mut(&peer)
            .filter(|ping| ping.active_run == Some(run_id))
        else {
            return false;
        };
        ping.error_seq = if result.failure.is_some() {
            Some(diagnostics::next_error_seq())
        } else {
            None
        };
        ping.last = Some(result);
        true
    }

    pub(crate) fn diagnostic(&self, devices: &[node::Device]) -> LinkDiagnostic {
        let log_name = self.log_path.as_ref().and_then(|path| {
            let text = path.to_string_lossy();
            text.rsplit(['/', '\\'])
                .find(|segment| !segment.is_empty())
                .map(ToOwned::to_owned)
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
            let mut own_ping_rtt: Option<Duration> = None;
            let ping_note = match ping {
                Some(Ping {
                    last: Some(result),
                    error_seq,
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
                    } else {
                        let (total, response) = ping_times(result);
                        own_ping_rtt = Some(response.unwrap_or(total));
                    }
                    format!(" · {}", ping_message(result))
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
                let route = selected
                    .map_or_else(|| "未选中路径".to_owned(), |path| path_label(path, devices));
                let rtt = match selected.and_then(|path| path_quality(path).0) {
                    Some(us) => format_rtt_us(us),
                    None => own_ping_rtt.map_or_else(|| "—".into(), milliseconds),
                };
                let lost_packets =
                    format_lost_packets(selected.and_then(|path| path_quality(path).1));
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
                    rtt: own_ping_rtt.map_or_else(|| "—".into(), milliseconds),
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
        let Ok(peer) = peer_id.parse::<EndpointId>() else {
            return "当前无连接".to_owned();
        };
        let Some(link) = self
            .current
            .as_ref()
            .and_then(|current| current.peers.iter().find(|row| row.peer == peer))
        else {
            return "当前无连接".to_owned();
        };
        let Some(session) = &link.session else {
            return "当前无连接".to_owned();
        };
        let selected = session.paths.iter().find(|path| path.selected);
        let route =
            selected.map_or_else(|| "未选中路径".to_owned(), |path| path_label(path, devices));
        match selected.and_then(|path| path_quality(path).0) {
            Some(us) => format!("{route} {}", format_rtt_us(us)),
            None => route,
        }
    }
}

#[cfg(feature = "host-runtime")]
pub(crate) struct Controller {
    log: Option<LinkLog>,
    tasks: JoinSet<()>,
    running: BTreeMap<EndpointId, (u64, AbortHandle)>,
    throughput_tasks: BTreeMap<EndpointId, (u64, Arc<NativeClient>, AbortHandle)>,
    service_throughput_tasks: BTreeMap<EndpointId, (u64, AbortHandle)>,
    next_run_id: u64,
    snapshot_seq: Arc<tokio::sync::Mutex<u64>>,
}

#[cfg(feature = "host-runtime")]
impl Controller {
    pub(crate) fn start(base: &Path, state: &Mutex<node::Snapshot>) -> Self {
        let log = match open_log(base) {
            Ok((path, log)) => {
                state.lock().expect("onboarding view state").links.log_path = Some(path);
                Some(log)
            }
            Err(error) => {
                state.lock().expect("onboarding view state").links.log_error =
                    diagnostics::record_error(format!("无法创建本次日志 · {error}"));
                None
            }
        };
        Self {
            log,
            tasks: JoinSet::new(),
            running: BTreeMap::new(),
            throughput_tasks: BTreeMap::new(),
            service_throughput_tasks: BTreeMap::new(),
            next_run_id: 0,
            snapshot_seq: Arc::new(tokio::sync::Mutex::new(0)),
        }
    }

    pub(crate) async fn next_seq(&self) -> u64 {
        let mut seq = self.snapshot_seq.lock().await;
        *seq += 1;
        *seq
    }

    pub(crate) async fn read_member_links(&self, client: &NativeClient) -> (u64, MemberLinks) {
        let mut seq = self.snapshot_seq.lock().await;
        let current = client.member_links().await;
        *seq += 1;
        (*seq, current)
    }

    pub(crate) fn new_service() -> Self {
        Self {
            log: None,
            tasks: JoinSet::new(),
            running: BTreeMap::new(),
            throughput_tasks: BTreeMap::new(),
            service_throughput_tasks: BTreeMap::new(),
            next_run_id: 0,
            snapshot_seq: Arc::new(tokio::sync::Mutex::new(0)),
        }
    }

    pub(crate) fn set_service_log_status(
        view: &mut Snapshot,
        path: Option<PathBuf>,
        log_error: Option<String>,
    ) {
        view.set_service_log_status(path, log_error);
    }

    pub(crate) fn start_service_ping(
        &mut self,
        control: miopunch_native_probe::windows_service::user_bridge::UserControlClient,
        view: Arc<Mutex<node::Snapshot>>,
        network: NetworkAnchor,
        peer: EndpointId,
    ) {
        use miocube_types::host_ipc::{UserControlRequest, UserControlResponse};
        let snapshot_seq = self.snapshot_seq.clone();
        let peer_str = peer.to_string();
        self.start_ping_with(
            view,
            network.clone(),
            peer,
            Duration::from_secs(1),
            move || {
                let control = control.clone();
                let snapshot_seq = snapshot_seq.clone();
                let peer_str = peer_str.clone();
                let network = network.clone();
                async move {
                    let resp = control
                        .call(UserControlRequest::PingMember { peer: peer_str })
                        .await;
                    let mut seq = snapshot_seq.lock().await;
                    *seq += 1;
                    let failed = |stage, reason| MemberPing {
                        request_id: 0,
                        network,
                        session_id: None,
                        acquisition: None,
                        total_time: Duration::ZERO,
                        response_time: None,
                        failure: Some(miopunch_native_probe::native_client::MemberPingFailure {
                            stage,
                            reason,
                        }),
                    };
                    let (ping, links) = match resp {
                        Ok(UserControlResponse::PingResult { ping, links }) => {
                            match MemberPing::try_from(ping) {
                                Ok(ping) => (ping, MemberLinks::try_from(links).ok()),
                                Err(_) => (
                                    failed(MemberPingStage::Response, "解析测速结果失败".into()),
                                    None,
                                ),
                            }
                        }
                        Ok(UserControlResponse::Error { message }) => {
                            (failed(MemberPingStage::Connect, message), None)
                        }
                        Ok(_) => (
                            failed(
                                MemberPingStage::Response,
                                "后台服务返回了意外的 Ping 响应".into(),
                            ),
                            None,
                        ),
                        Err(error) => (failed(MemberPingStage::Connect, error.to_string()), None),
                    };
                    (ping, *seq, links)
                }
            },
        );
    }

    pub(crate) fn start_service_throughput(
        &mut self,
        control: miopunch_native_probe::windows_service::user_bridge::UserControlClient,
        view: Arc<Mutex<node::Snapshot>>,
        network: NetworkAnchor,
        peer: EndpointId,
        mode: LinkThroughputMode,
    ) {
        use miocube_types::host_ipc::{UserControlEvent, UserControlRequest, UserControlResponse};
        let run_id = {
            self.next_run_id = self.next_run_id.wrapping_add(1);
            self.next_run_id
        };
        if !view
            .lock()
            .expect("onboarding view state")
            .links
            .begin_throughput(network.clone(), peer, run_id, mode)
        {
            return;
        }
        let mut events = control.subscribe_events();
        let peer_str = peer.to_string();
        let task_view = view.clone();
        if let Some((_, old_handle)) = self.service_throughput_tasks.remove(&peer) {
            old_handle.abort();
        }
        let handle = self.tasks.spawn(async move {
            let started = control
                .call(UserControlRequest::StartLinkThroughput {
                    token: run_id,
                    peer: peer_str.clone(),
                    mode,
                })
                .await;
            match started {
                Ok(UserControlResponse::Ok) => {}
                Ok(UserControlResponse::Error { .. }) | Ok(_) | Err(_) => {
                    task_view
                        .lock()
                        .expect("onboarding view state")
                        .links
                        .finish_throughput(
                            network,
                            peer,
                            run_id,
                            LinkThroughputResult {
                                mode,
                                streams: 0,
                                bytes: 0,
                                elapsed_ms: 0,
                                mb_per_sec: 0.0,
                                mbps: 0.0,
                                path_kind: None,
                                rtt: None,
                                lost_packets_delta: 0,
                                path_switches: 0,
                                stop_reason: LinkThroughputStopReason::Failed,
                                failure: Some(LinkThroughputFailure::NotConnected),
                                detail: None,
                            },
                        );
                    return;
                }
            }
            loop {
                match events.recv().await {
                    Ok(UserControlEvent::ThroughputSample {
                        token: ev_id,
                        sample,
                        ..
                    }) if ev_id == run_id => {
                        let parsed = LinkThroughputSample::from(sample);
                        if !task_view
                            .lock()
                            .expect("onboarding view state")
                            .links
                            .update_throughput(network.clone(), peer, run_id, parsed)
                        {
                            return;
                        }
                    }
                    Ok(UserControlEvent::ThroughputFinished {
                        token: ev_id,
                        result,
                        ..
                    }) if ev_id == run_id => {
                        let parsed = LinkThroughputResult::from(result);
                        task_view
                            .lock()
                            .expect("onboarding view state")
                            .links
                            .finish_throughput(network, peer, run_id, parsed);
                        return;
                    }
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        });
        self.service_throughput_tasks.insert(peer, (run_id, handle));
    }

    pub(crate) async fn stop_service_throughput(
        &mut self,
        control: &miopunch_native_probe::windows_service::user_bridge::UserControlClient,
        view: &Mutex<node::Snapshot>,
        network: NetworkAnchor,
        peer: EndpointId,
    ) {
        use miocube_types::host_ipc::UserControlRequest;
        if let Some((_, handle)) = self.service_throughput_tasks.remove(&peer) {
            handle.abort();
        }
        if view
            .lock()
            .expect("onboarding view state")
            .links
            .cancel_throughput(network, peer)
        {
            let _ = control
                .call(UserControlRequest::StopLinkThroughput {
                    peer: peer.to_string(),
                })
                .await;
        }
    }

    pub(crate) fn stop_service_probes(&mut self, view: &mut Snapshot) {
        for (peer, (run_id, handle)) in std::mem::take(&mut self.service_throughput_tasks) {
            handle.abort();
            if let Some(probe) = view.throughput.get_mut(&peer)
                && let Throughput::Running {
                    run_id: active,
                    mode,
                    latest,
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
        for (peer, (run_id, handle)) in std::mem::take(&mut self.running) {
            handle.abort();
            if let Some(ping) = view.pings.get_mut(&peer)
                && ping.active_run == Some(run_id)
            {
                ping.active_run = None;
            }
        }
    }

    #[cfg(test)]
    fn new_without_log() -> Self {
        Self {
            log: None,
            tasks: JoinSet::new(),
            running: BTreeMap::new(),
            throughput_tasks: BTreeMap::new(),
            service_throughput_tasks: BTreeMap::new(),
            next_run_id: 0,
            snapshot_seq: Arc::new(tokio::sync::Mutex::new(0)),
        }
    }

    pub(crate) fn refresh(&mut self, view: &mut Snapshot, seq: u64, current: Option<MemberLinks>) {
        let log_error = self.log.as_ref().and_then(LinkLog::error);
        view.refresh(
            seq,
            current,
            log_error.map(|error| format!("日志写入失败 · {error}")),
        );
        self.running.retain(|peer, (run_id, handle)| {
            let active = view
                .pings
                .get(peer)
                .is_some_and(|ping| ping.active_run == Some(*run_id));
            if !active {
                handle.abort();
            }
            active
        });
        self.throughput_tasks
            .retain(|peer, (run_id, client, handle)| {
                let active = view.throughput_run_id(*peer) == Some(*run_id);
                if !active {
                    client.stop_link_throughput(*peer);
                    handle.abort();
                }
                active
            });
        self.service_throughput_tasks
            .retain(|peer, (run_id, handle)| {
                let active = view.throughput_run_id(*peer) == Some(*run_id);
                if !active {
                    handle.abort();
                }
                active
            });
        while self.tasks.try_join_next().is_some() {}
    }

    pub(crate) fn start_ping(
        &mut self,
        client: Arc<NativeClient>,
        view: Arc<Mutex<node::Snapshot>>,
        network: NetworkAnchor,
        peer: EndpointId,
    ) {
        let snapshot_seq = self.snapshot_seq.clone();
        self.start_ping_with(view, network, peer, Duration::from_secs(1), move || {
            let client = client.clone();
            let snapshot_seq = snapshot_seq.clone();
            async move {
                let result = client.ping_member(peer).await;
                let mut seq = snapshot_seq.lock().await;
                let current = client.member_links().await;
                *seq += 1;
                (result, *seq, Some(current))
            }
        });
    }

    fn start_ping_with<F, Fut>(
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
                .get(&peer)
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
                    .get(&peer)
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
                if !keep_going {
                    return;
                }
                sleep_until(next).await;
            }
        });
        state.links.pings.insert(
            peer,
            Ping {
                active_run: Some(run_id),
                last: None,
                error_seq: None,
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
            && let Some(ping) = state.links.pings.get_mut(&peer)
            && ping.active_run.take().is_some()
            && let Some((_, handle)) = self.running.remove(&peer)
        {
            handle.abort();
        }
    }

    pub(crate) fn start_throughput(
        &mut self,
        client: Arc<NativeClient>,
        view: Arc<Mutex<node::Snapshot>>,
        network: NetworkAnchor,
        peer: EndpointId,
        mode: LinkThroughputMode,
    ) {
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
        let task_client = client.clone();
        let sample_view = view.clone();
        let task = self.tasks.spawn(async move {
            let result = task_client
                .run_link_throughput(peer, mode, move |sample| {
                    sample_view
                        .lock()
                        .expect("onboarding view state")
                        .links
                        .update_throughput(network, peer, run_id, sample);
                })
                .await;
            view.lock()
                .expect("onboarding view state")
                .links
                .finish_throughput(network, peer, run_id, result);
        });
        if let Some((_, prev_client, previous)) =
            self.throughput_tasks.insert(peer, (run_id, client, task))
        {
            prev_client.stop_link_throughput(peer);
            previous.abort();
        }
    }

    pub(crate) fn stop_throughput(
        &mut self,
        view: &Mutex<node::Snapshot>,
        network: NetworkAnchor,
        peer: EndpointId,
    ) {
        if view
            .lock()
            .expect("onboarding view state")
            .links
            .cancel_throughput(network, peer)
            && let Some((_, client, _task)) = self.throughput_tasks.remove(&peer)
        {
            // Signal the probe's CancellationToken so sending halts immediately
            // while the background task still writes its final summary to link-*.log.
            client.stop_link_throughput(peer);
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) async fn stop_probes(&mut self) {
        self.tasks.shutdown().await;
        self.running.clear();
        self.throughput_tasks.clear();
        self.service_throughput_tasks.clear();
    }

    #[cfg(any(windows, test))]
    pub(crate) fn finish_log(&mut self) {
        if let Some(log) = self.log.take() {
            let _ = log.finish();
        }
    }
}

#[cfg(feature = "host-runtime")]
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

#[derive(Clone, Copy)]
pub(crate) struct Panel {
    expanded: Signal<Option<(NetworkAnchor, EndpointId)>>,
}

impl Panel {
    pub(crate) fn new() -> Self {
        Self {
            expanded: signal(None),
        }
    }

    pub(crate) fn render(self, ui: Ui) -> AnyElement {
        let log_error = computed(move || {
            ui.state.with(|state| {
                state
                    .links
                    .log_error
                    .as_ref()
                    .map(|error| error.text.clone())
            })
        });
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

        view()
            .gap_3()
            .child(when(
                move || log_error.with(Option::is_some),
                move || text(move || log_error.get().unwrap_or_default()),
            ))
            .child(when(
                move || relay_availability.get() == Some(true),
                move || {
                    control(
                        move || {
                            let enabled = ui.state.with(|state| {
                                state
                                    .links
                                    .current
                                    .as_ref()
                                    .is_some_and(|links| links.member_data_relay_enabled)
                            });
                            if enabled {
                                "成员数据中继已开启 · 关闭"
                            } else {
                                "成员数据中继已关闭 · 开启"
                            }
                        },
                        move || {
                            let enabled = ui.state.with_untracked(|state| {
                                state
                                    .links
                                    .current
                                    .as_ref()
                                    .is_some_and(|links| links.member_data_relay_enabled)
                            });
                            ui.send(node::Action::MemberDataRelayEnabled(!enabled));
                        },
                    )
                },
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
                move |key, _| self.row(ui, key),
            ))
            .into_element()
    }

    fn row(self, ui: Ui, key: ReadSignal<(NetworkAnchor, EndpointId)>) -> AnyElement {
        // `each` keys this row by `(network, peer)`, which stay fixed for these controls.
        let (network, peer) = key.get_untracked();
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

        let probing = computed(move || ui.state.with(|state| state.links.throughput_running(peer)));
        let has_probe_line = computed(move || {
            ui.state
                .with(|state| state.links.throughput.contains_key(&peer))
        });

        let actions = view()
            .flex_row()
            .flex_wrap()
            .gap_2()
            .child(when(
                move || has_session.get(),
                move || {
                    control(
                        move || {
                            if expanded.get() {
                                "收起路径"
                            } else {
                                "展开路径"
                            }
                        },
                        move || {
                            let current = self.expanded.get_untracked() == Some((network, peer));
                            self.expanded
                                .set(if current { None } else { Some((network, peer)) });
                        },
                    )
                },
            ))
            .child(control(
                move || if running.get() { "停止 Ping" } else { "Ping" },
                move || {
                    let active = ui.state.with_untracked(|state| {
                        state
                            .links
                            .pings
                            .get(&peer)
                            .is_some_and(|ping| ping.active_run.is_some())
                    });
                    if active {
                        ui.send(node::Action::StopPing(network, peer));
                    } else {
                        ui.send(node::Action::StartPing(network, peer));
                    }
                },
            ));

        let actions = [
            LinkThroughputMode::Channel1,
            LinkThroughputMode::Channel4,
            LinkThroughputMode::RawTcp1,
            LinkThroughputMode::RawTcp4,
        ]
        .into_iter()
        .fold(actions, |actions, mode| {
            actions.child(
                button()
                    .px_3()
                    .py_2()
                    .rounded(px(8.0))
                    .bg(move || theme().secondary)
                    .active(|style| style.opacity(0.75))
                    .disabled(move || probing.get())
                    .disabled_style(|style| style.opacity(0.5))
                    .on_press(move || ui.send(node::Action::StartThroughput(network, peer, mode)))
                    .child(text(throughput_label(mode)).text_color(move || theme().foreground)),
            )
        })
        .child(when(
            move || probing.get(),
            move || {
                control("停止测速", move || {
                    ui.send(node::Action::StopThroughput(network, peer))
                })
            },
        ));

        view()
            .gap_2()
            .child(text(move || {
                ui.state.with(|state| peer_label(&state.devices, &peer_id))
            }))
            .child(text(move || {
                ui.state
                    .with(|state| peer_session_summary(state, network, peer))
            }))
            .child(actions)
            .child(when(
                move || expanded.get() && has_session.get(),
                move || {
                    each(path_ids, String::clone, move |path_id, _| {
                        let id = path_id.get_untracked();
                        text(move || {
                            ui.state
                                .with(|state| peer_path_line(state, network, peer, &id))
                        })
                    })
                },
            ))
            .child(when(
                move || has_ping_line.get(),
                move || text(move || ui.state.with(|state| peer_ping_line(state, peer))),
            ))
            .child(when(
                move || has_probe_line.get(),
                move || text(move || ui.state.with(|state| throughput_line(&state.links, peer))),
            ))
            .into_element()
    }
}

fn peer_session_summary(
    state: &node::Snapshot,
    network: NetworkAnchor,
    peer: EndpointId,
) -> String {
    let Some(link) = state.links.peer_link(network, peer) else {
        return "0 条会话 · 0 条数据路径 · 当前无连接".into();
    };
    let Some(session) = &link.session else {
        return "0 条会话 · 0 条数据路径 · 当前无连接".into();
    };
    let selected = session.paths.iter().find(|path| path.selected).map_or_else(
        || "当前未选中数据路径".to_owned(),
        |path| {
            let label = path_label(path, &state.devices);
            if let Some(rtt_us) = path_quality(path).0 {
                format!("当前选中{label} · RTT {}", format_rtt_us(rtt_us))
            } else {
                format!("当前选中{label}")
            }
        },
    );
    format!("1 条会话 · {} 条数据路径 · {selected}", session.paths.len())
}

fn peer_path_line(
    state: &node::Snapshot,
    network: NetworkAnchor,
    peer: EndpointId,
    path_id: &str,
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
    let kind = path_label(path, &state.devices);
    let rtt = path_quality(path)
        .0
        .map_or_else(|| "—".into(), format_rtt_us);
    let lost = format_lost_packets(path_quality(path).1);
    format!(
        "路径 {} · {kind}{selected} · RTT {rtt} · 累计丢包 {lost}",
        path.id
    )
}

fn peer_ping_line(state: &node::Snapshot, peer: EndpointId) -> String {
    match state.links.pings.get(&peer) {
        Some(Ping {
            last: Some(result), ..
        }) => ping_message(result),
        Some(Ping {
            active_run: Some(_),
            last: None,
            ..
        }) => "Ping 进行中…".into(),
        _ => String::new(),
    }
}

fn throughput_label(mode: LinkThroughputMode) -> &'static str {
    match mode {
        LinkThroughputMode::Channel1 => "通道 1流",
        LinkThroughputMode::Channel4 => "通道 4流",
        LinkThroughputMode::RawTcp1 => "裸TCP 1流",
        LinkThroughputMode::RawTcp4 => "裸TCP 4流",
    }
}

fn throughput_path_tag(kind: Option<MemberPathKind>) -> &'static str {
    match kind {
        Some(MemberPathKind::Direct) => "直连",
        Some(MemberPathKind::Relay) => "中继",
        None => "待定",
    }
}

fn format_sample_detail(sample: &LinkThroughputSample) -> String {
    let path = throughput_path_tag(sample.path_kind);
    #[cfg(feature = "host-runtime")]
    let rtt_us = sample.rtt.map(|rtt| rtt.as_micros() as u64);
    #[cfg(not(feature = "host-runtime"))]
    let rtt_us = sample.rtt_us;
    let rtt = rtt_us
        .map(|us| format!(" · RTT {}", format_rtt_us(us)))
        .unwrap_or_default();
    let switches = if sample.path_switches > 0 {
        format!(" · 切路 {} 次", sample.path_switches)
    } else {
        String::new()
    };
    format!(
        "{:.1} MB/s ({:.1} Mb/s) · 路径 {path}{rtt} · 丢包 +{} · {:.0}s{switches}",
        sample.mb_per_sec,
        sample.mbps,
        sample.lost_packets_delta,
        sample.elapsed_ms as f64 / 1000.0,
    )
}

fn throughput_line(state: &Snapshot, peer: EndpointId) -> String {
    use LinkThroughputFailure as Failure;
    match state.throughput.get(&peer) {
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
                .map(|sample| format!(" · {}", format_sample_detail(sample)))
                .unwrap_or_default();
            format!("测速({}){status}{detail}", throughput_label(*mode))
        }
        Some(Throughput::Finished(result)) => {
            let label = throughput_label(result.mode);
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
                format!("测速({label})失败：{reason}")
            } else {
                let path = throughput_path_tag(result.path_kind);
                #[cfg(feature = "host-runtime")]
                let rtt_us = result.rtt.map(|rtt| rtt.as_micros() as u64);
                #[cfg(not(feature = "host-runtime"))]
                let rtt_us = result.rtt_us;
                let rtt = rtt_us
                    .map(|us| format!(" · RTT {}", format_rtt_us(us)))
                    .unwrap_or_default();
                let switches = if result.path_switches > 0 {
                    format!(" · 切路 {} 次", result.path_switches)
                } else {
                    String::new()
                };
                let stop_suffix = match result.stop_reason {
                    LinkThroughputStopReason::SafetyCapReached => " · 达 5 分钟上限",
                    LinkThroughputStopReason::ManualStop => " · 已手动停止",
                    LinkThroughputStopReason::Completed | LinkThroughputStopReason::Failed => "",
                };
                format!(
                    "测速({label})：{:.1} MB/s ({:.1} Mb/s) · 路径 {path}{rtt} · 丢包 +{} · {:.1}s · {:.0} MB{switches}{stop_suffix}",
                    result.mb_per_sec,
                    result.mbps,
                    result.lost_packets_delta,
                    result.elapsed_ms as f64 / 1000.0,
                    result.bytes as f64 / 1_000_000.0,
                )
            }
        }
        None => String::new(),
    }
}

#[cfg(feature = "host-runtime")]
fn path_quality(path: &MemberLinkPath) -> (Option<u64>, Option<u64>) {
    (path.quality.rtt_us, path.quality.lost_packets)
}
#[cfg(not(feature = "host-runtime"))]
fn path_quality(path: &MemberLinkPath) -> (Option<u64>, Option<u64>) {
    (path.rtt_us, path.lost_packets)
}

fn address_scope_label(scope: &str) -> &'static str {
    match scope {
        "private-lan" => "内网（private-lan）",
        "public" => "公网（public）",
        "overlay" => "虚拟隧道（overlay）",
        _ => "未知",
    }
}

fn path_label(path: &MemberLinkPath, devices: &[node::Device]) -> String {
    if let Some(via) = path.relay_via {
        return format!("经 {} 中继", peer_label(devices, &via.to_string()));
    }
    #[cfg(feature = "host-runtime")]
    let scope = path.address_scope.map(|scope| scope.as_str());
    #[cfg(not(feature = "host-runtime"))]
    let scope = path.address_scope.as_deref();
    match path.kind {
        MemberPathKind::Direct => match scope {
            Some(scope) => format!("直连 · {}", address_scope_label(scope)),
            None => "直连".into(),
        },
        MemberPathKind::Relay => "中继".into(),
    }
}

fn format_rtt_us(us: u64) -> String {
    format!("{:.1} ms", us as f64 / 1000.0)
}

fn format_lost_packets(lost: Option<u64>) -> String {
    lost.map_or_else(|| "—".into(), |packets| format!("{packets} 包"))
}

fn ping_stage_label(stage: MemberPingStage) -> &'static str {
    match stage {
        MemberPingStage::Ready => "检查节点",
        MemberPingStage::Connect => "取得会话",
        MemberPingStage::OpenStream => "打开业务流",
        MemberPingStage::Send => "发送请求",
        MemberPingStage::Response => "等待响应",
    }
}

#[cfg(feature = "host-runtime")]
fn ping_times(result: &MemberPing) -> (Duration, Option<Duration>) {
    (result.total_time, result.response_time)
}
#[cfg(not(feature = "host-runtime"))]
fn ping_times(result: &MemberPing) -> (Duration, Option<Duration>) {
    (
        Duration::from_micros(result.total_time_us),
        result.response_time_us.map(Duration::from_micros),
    )
}

fn ping_message(result: &MemberPing) -> String {
    let (total, response) = ping_times(result);
    let total = milliseconds(total);
    let request = result.request_id;
    #[cfg(feature = "host-runtime")]
    let connection = match result.acquisition {
        Some(MemberAcquisition::Reused) => " · 复用会话",
        Some(MemberAcquisition::Joined { .. } | MemberAcquisition::Started { .. }) => {
            if result.session_id.is_some() {
                " · 新建会话"
            } else {
                " · 尝试新建会话"
            }
        }
        None => "",
    };
    #[cfg(not(feature = "host-runtime"))]
    let connection = ""; // The IPC snapshot carries timings, not acquisition history.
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
    use miopunch_native_probe::native_client::{
        MemberLinkSession, MemberPathQuality, MemberPingFailure,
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
        snapshot.refresh(1, Some(make_links(network, peer, None)), None);
        snapshot.pings.insert(
            peer,
            Ping {
                active_run: Some(7),
                last: None,
                error_seq: None,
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
        assert_eq!(snapshot.current, Some(relay_links));
        assert_eq!(
            snapshot.pings.get(&peer).and_then(|p| p.last.clone()),
            Some(ping1)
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
        assert_eq!(snapshot.current, Some(direct_links));
        assert_eq!(
            snapshot.pings.get(&peer).and_then(|p| p.last.clone()),
            Some(ping2)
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
        snapshot.refresh(1, Some(initial_links), None);
        snapshot.pings.insert(
            peer,
            Ping {
                active_run: Some(9),
                last: None,
                error_seq: None,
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
        assert_eq!(snapshot.current, Some(degraded_links));
        assert_eq!(
            snapshot.pings.get(&peer).and_then(|p| p.last.clone()),
            Some(err_ping.clone())
        );

        // Simulate user clicking Stop: active_run cleared, late probe must not overwrite last or current.
        snapshot.pings.get_mut(&peer).unwrap().active_run = None;
        let stale_links = make_links(
            network,
            peer,
            Some(make_session(MemberPathKind::Relay, 99_000, 5)),
        );
        let late_ping = make_ping_ok(network, 2, 99);
        assert!(!snapshot.apply_ping_round(network, peer, 9, late_ping, 3, Some(stale_links)));
        assert_eq!(
            snapshot.pings.get(&peer).and_then(|p| p.last.clone()),
            Some(err_ping)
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
        view.refresh(1, Some(current.clone()), None);
        view.set_test_ping_running(peer, 3);
        assert!(view.begin_throughput(network, other, 4, LinkThroughputMode::Channel1));

        let failed = make_ping_err(network, 1, "control request timed out");
        assert!(view.apply_ping_round(network, peer, 3, failed.clone(), 2, None));
        assert_eq!(view.current, Some(current));
        assert_eq!(view.current_seq, 1);
        assert_eq!(view.throughput_run_id(other), Some(4));
        assert_eq!(view.pings[&peer].last.as_ref(), Some(&failed));
    }

    #[tokio::test]
    async fn control_disconnect_settles_and_cancels_the_throughput_subscription() {
        let network = test_network(0);
        let peer = test_peer(1);
        let mut controller = Controller::new_service();
        let mut view = Snapshot::default();
        view.refresh(1, Some(make_links(network, peer, None)), None);
        assert!(view.begin_throughput(network, peer, 7, LinkThroughputMode::Channel1));
        let handle = controller.tasks.spawn(std::future::pending::<()>());
        controller
            .service_throughput_tasks
            .insert(peer, (7, handle));

        controller.stop_service_probes(&mut view);
        assert!(controller.service_throughput_tasks.is_empty());
        assert_eq!(view.throughput_run_id(peer), None);
        assert!(matches!(
            view.throughput.get(&peer),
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
            .refresh(1, Some(make_links(network, peer, None)), None);

        let round = Arc::new(AtomicUsize::new(0));
        let round_probe = round.clone();
        let mut controller = Controller::new_without_log();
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
                    .get(&peer)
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
                .peer_link(network, peer)
                .and_then(|l| l.session.as_ref());
            assert!(
                session.is_some(),
                "current links must be updated immediately after ping round"
            );
            assert_eq!(session.unwrap().paths[0].quality.rtt_us, Some(4_200));
            assert_eq!(
                guard
                    .links
                    .pings
                    .get(&peer)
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
        let ping = guard.links.pings.get(&peer).expect("ping entry retained");
        assert!(ping.active_run.is_none());
        assert_eq!(ping.last.as_ref().map(|p| p.request_id), Some(1));
        assert!(
            guard
                .links
                .peer_link(network, peer)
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
            "dial failed token: spaced_secret Authorization: Bearer shorttok miopunch://invite/LEAK",
        );
        let rendered = ping_message(&ping);
        for forbidden in ["spaced_secret", "shorttok", "LEAK", "miopunch://invite/"] {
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
            None,
        );
        snapshot.set_test_ping_running(peer_b, 1);
        let current = snapshot.current.clone().unwrap();
        assert!(snapshot.apply_ping_round(
            network,
            peer_b,
            1,
            make_ping_ok(network, 1, 9),
            2,
            Some(current)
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
        node_state.links.refresh(1, Some(links.clone()), None);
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

    #[test]
    fn path_label_displays_three_tier_address_scope() {
        use miopunch_native_probe::AddressScope;

        let make = |address_scope| MemberLinkPath {
            id: "p".into(),
            kind: MemberPathKind::Direct,
            selected: true,
            address_scope,
            relay_via: None,
            quality: MemberPathQuality::default(),
        };

        assert_eq!(
            path_label(&make(Some(AddressScope::PrivateLan)), &[]),
            "直连 · 内网（private-lan）"
        );
        assert_eq!(
            path_label(&make(Some(AddressScope::Public)), &[]),
            "直连 · 公网（public）"
        );
        assert_eq!(
            path_label(&make(Some(AddressScope::Overlay)), &[]),
            "直连 · 虚拟隧道（overlay）"
        );
        assert_eq!(path_label(&make(None), &[]), "直连");
    }
}

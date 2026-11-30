use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use miopunch_native_probe::{
    management_auth::NetworkAnchor,
    native_client::{
        EndpointId, LinkLog, MemberAcquisition, MemberLink, MemberLinks, MemberPathKind,
        MemberPing, MemberPingStage, NativeClient,
    },
};
use nsh_core::{
    element::{self, AnyElement},
    prelude::*,
};
use tokio::{
    task::{AbortHandle, Id, JoinSet},
    time::{Instant, sleep_until},
};

use crate::{Ui, control, node, peer_label, shell_path};

#[derive(Clone, Default, PartialEq)]
pub(crate) struct Snapshot {
    current: Option<MemberLinks>,
    pings: BTreeMap<EndpointId, Ping>,
    log_path: Option<PathBuf>,
    log_error: Option<String>,
}

#[derive(Clone, PartialEq)]
struct Ping {
    task: Option<Id>,
    last: Option<MemberPing>,
}

impl Snapshot {
    fn contains(&self, network: NetworkAnchor, peer: EndpointId) -> bool {
        self.current.as_ref().is_some_and(|links| {
            links.network == network && links.peers.iter().any(|row| row.peer == peer)
        })
    }

    pub(crate) fn refresh(&mut self, current: Option<MemberLinks>, log_error: Option<String>) {
        if self.current.as_ref().map(|links| links.network)
            != current.as_ref().map(|links| links.network)
        {
            self.pings.clear();
        }
        self.current = current;
        self.pings.retain(|peer, _| {
            self.current
                .as_ref()
                .is_some_and(|current| current.peers.iter().any(|row| &row.peer == peer))
        });
        if log_error.is_some() {
            self.log_error = log_error;
        }
    }
}

pub(crate) struct Controller {
    log: Option<LinkLog>,
    tasks: JoinSet<()>,
    running: BTreeMap<EndpointId, AbortHandle>,
}

impl Controller {
    pub(crate) fn start(base: &Path, state: &Mutex<node::Snapshot>) -> Self {
        let log = match open_log(base) {
            Ok((path, log)) => {
                state.lock().expect("onboarding view state").links.log_path = Some(path);
                Some(log)
            }
            Err(error) => {
                state.lock().expect("onboarding view state").links.log_error =
                    Some(format!("无法创建本次日志 · {error}"));
                None
            }
        };
        Self {
            log,
            tasks: JoinSet::new(),
            running: BTreeMap::new(),
        }
    }

    pub(crate) fn refresh(&mut self, view: &mut Snapshot, current: Option<MemberLinks>) {
        let log_error = self.log.as_ref().and_then(LinkLog::error);
        view.refresh(
            current,
            log_error.map(|error| format!("日志写入失败 · {error}")),
        );
        self.running.retain(|peer, handle| {
            let active = view.pings.get(peer).and_then(|ping| ping.task) == Some(handle.id());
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
        let mut state = view.lock().expect("onboarding view state");
        if !state.links.contains(network, peer)
            || state
                .links
                .pings
                .get(&peer)
                .is_some_and(|ping| ping.task.is_some())
        {
            return;
        }
        let task_view = view.clone();
        let task = self.tasks.spawn(async move {
            let id = tokio::task::id();
            loop {
                if task_view
                    .lock()
                    .expect("onboarding view state")
                    .links
                    .pings
                    .get(&peer)
                    .and_then(|ping| ping.task)
                    != Some(id)
                {
                    return;
                }
                let next = Instant::now() + Duration::from_secs(1);
                let result = client.ping_member(peer).await;
                let current = client.member_links().await;
                {
                    let mut state = task_view.lock().expect("onboarding view state");
                    let Some(ping) = state
                        .links
                        .pings
                        .get_mut(&peer)
                        .filter(|ping| ping.task == Some(id))
                    else {
                        return;
                    };
                    if result.network != network
                        || current.network != network
                        || !current.peers.iter().any(|row| row.peer == peer)
                    {
                        state.links.pings.remove(&peer);
                        return;
                    }
                    ping.last = Some(result);
                }
                sleep_until(next).await;
            }
        });
        state.links.pings.insert(
            peer,
            Ping {
                task: Some(task.id()),
                last: None,
            },
        );
        if let Some(previous) = self.running.insert(peer, task) {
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
            && ping.task.take().is_some()
            && let Some(handle) = self.running.remove(&peer)
        {
            handle.abort();
        }
    }

    pub(crate) async fn stop_pings(&mut self) {
        self.tasks.shutdown().await;
        self.running.clear();
    }

    pub(crate) fn finish_log(&mut self) {
        if let Some(log) = self.log.take() {
            let _ = log.finish();
        }
    }
}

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
    open_error: Signal<Option<String>>,
}

impl Panel {
    pub(crate) fn new() -> Self {
        Self {
            expanded: signal(None),
            open_error: signal(None),
        }
    }

    pub(crate) fn render(self, ui: Ui, state: &Snapshot, devices: &[node::Device]) -> AnyElement {
        let mut panel = view().gap_3();
        if let Some(path) = &state.log_path {
            let path = path.clone();
            panel = panel.child(control("打开本次日志", move || {
                self.open_error.set(None);
                let path = shell_path(&path);
                ui.owner.run(|| {
                    spawn(async move {
                        if let Err(error) = element::open_path(path).await {
                            self.open_error
                                .set(Some(format!("无法打开本次日志 · {error}")));
                        }
                    });
                });
            }));
        }
        if let Some(error) = state.log_error.as_ref() {
            panel = panel.child(text(error.clone()));
        }
        if let Some(error) = self.open_error.get() {
            panel = panel.child(text(error));
        }
        let Some(links) = state.current.as_ref() else {
            return panel.into_element();
        };
        let enabled = links.member_data_relay_enabled;
        panel = if links.member_data_relay_available {
            panel.child(control(
                if enabled { "成员数据中继已开启 · 关闭" } else { "成员数据中继已关闭 · 开启" },
                move || ui.send(node::Action::MemberDataRelayEnabled(!enabled)),
            ))
        } else {
            panel.child(text("本机资源设置已关闭成员数据中继。"))
        };
        if links.peers.is_empty() {
            return panel
                .child(text("当前网络还没有其他已准入设备。"))
                .into_element();
        }
        for link in &links.peers {
            let label = peer_label(devices, &link.peer.to_string());
            panel =
                panel.child(self.row(ui, links.network, link, state.pings.get(&link.peer), label, devices));
        }
        panel.into_element()
    }

    fn row(
        self,
        ui: Ui,
        network: NetworkAnchor,
        link: &MemberLink,
        ping: Option<&Ping>,
        label: String,
        devices: &[node::Device],
    ) -> AnyElement {
        let peer = link.peer;
        let key = (network, peer);
        let expanded = self.expanded.get() == Some(key);
        let mut row = view().gap_2().child(text(label));
        let mut actions = view().flex_row().flex_wrap().gap_2();
        if let Some(session) = &link.session {
            let selected = session.paths.iter().find(|path| path.selected).map_or_else(
                || "当前未选中数据路径".to_owned(),
                |path| format!("当前选中{}", path_label(path, devices)),
            );
            row = row.child(text(format!(
                "1 条会话 · {} 条数据路径 · {selected}",
                session.paths.len()
            )));
            actions = actions.child(control(
                if expanded {
                    "收起路径"
                } else {
                    "展开路径"
                },
                move || {
                    self.expanded.set(if expanded { None } else { Some(key) });
                },
            ));
        } else {
            row = row.child(text("0 条会话 · 0 条数据路径 · 当前无连接"));
        }
        let running = ping.is_some_and(|ping| ping.task.is_some());
        if running {
            actions = actions.child(control("停止 Ping", move || {
                ui.send(node::Action::StopPing(network, peer))
            }));
        } else {
            actions = actions.child(control("Ping", move || {
                ui.send(node::Action::StartPing(network, peer))
            }));
        }
        row = row.child(actions);
        if expanded && let Some(session) = &link.session {
            for path in &session.paths {
                let selected = if path.selected { " · 已选中" } else { "" };
                let kind = path_label(path, devices);
                let rtt = path
                    .quality
                    .rtt_us
                    .map_or_else(|| "—".into(), |us| format!("{:.1} ms", us as f64 / 1000.0));
                let lost = path
                    .quality
                    .lost_packets
                    .map_or_else(|| "—".into(), |packets| format!("{packets} 包"));
                row = row.child(text(format!(
                    "路径 {} · {kind}{selected} · RTT {rtt} · 累计丢包 {lost}",
                    path.id
                )));
            }
        }
        if let Some(result) = ping.and_then(|ping| ping.last.as_ref()) {
            row = row.child(text(ping_message(result)));
        } else if running {
            row = row.child(text("Ping 进行中…"));
        }
        row.into_element()
    }
}

fn path_label(path: &miopunch_native_probe::native_client::MemberLinkPath, devices: &[node::Device]) -> String {
    if let Some(via) = path.relay_via {
        return format!("经 {} 中继", peer_label(devices, &via.to_string()));
    }
    match path.kind {
        MemberPathKind::Direct => "直连".into(),
        MemberPathKind::Relay => "中继".into(),
    }
}

fn ping_message(result: &MemberPing) -> String {
    let total = milliseconds(result.total_time);
    let request = result.request_id;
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
    if let Some(failure) = &result.failure {
        let stage = match failure.stage {
            MemberPingStage::Ready => "检查节点",
            MemberPingStage::Connect => "取得会话",
            MemberPingStage::OpenStream => "打开业务流",
            MemberPingStage::Send => "发送请求",
            MemberPingStage::Response => "等待响应",
        };
        format!(
            "Ping #{request} 失败{connection} · 总耗时 {total} · {stage} · {}",
            failure.reason
        )
    } else {
        let response = result
            .response_time
            .map_or_else(|| "—".into(), milliseconds);
        format!("Ping #{request} 成功{connection} · 总耗时 {total} · 响应 {response}")
    }
}

fn milliseconds(duration: Duration) -> String {
    format!("{:.1} ms", duration.as_secs_f64() * 1000.0)
}

use std::collections::BTreeSet;

use miopunch_native_probe::{
    desktop_stream_experiment::{Codec, EncoderBackend, StreamIssue, ViewerPhase, ViewerStatus},
    native_client::MemberPathKind,
};
use nsh_core::{
    element::{AnyElement, each, when},
    prelude::*,
};

use crate::{
    Ui, control,
    diagnostics::{DiagnosticError, ServiceDiagnostic, ServiceSlot, sync_error},
    node,
};

pub enum Action {
    HostEnabled(bool),
    Access(String, bool),
    Open(String, Codec),
    Switch(Codec),
    Close,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ViewState {
    host_enabled: bool,
    host_ready: bool,
    allowed: BTreeSet<String>,
    viewer: Option<String>,
    encoder: Option<Codec>,
    encoder_backend: Option<EncoderBackend>,
    host_route: Option<MemberPathKind>,
    viewing: Option<String>,
    open_requests: u64,
    playback: ViewerStatus,
    error: Option<DiagnosticError>,
}

impl ViewState {
    fn open(&self) -> bool {
        self.viewing.is_some()
    }

    fn host_encoder_name(&self) -> Option<&'static str> {
        Some(self.encoder_backend?.implementation_name(self.encoder?))
    }

    fn media_line(&self) -> String {
        let phase = match self.playback.phase {
            ViewerPhase::Closed => "观看窗口未打开",
            ViewerPhase::Connecting => "正在连接",
            ViewerPhase::WaitingForKeyframe => "等待初始关键帧",
            ViewerPhase::Live => "实时观看",
            ViewerPhase::Reconnecting => "正在恢复 · 保留上一帧",
            ViewerPhase::Switching => "正在切换 · 保留上一帧",
        };
        let mut line = phase.to_owned();
        if let Some(codec) = self.playback.codec {
            line.push_str(&format!(" · {}", codec.label()));
        }
        if let Some(encoder) = self.playback.encoder_name() {
            line.push_str(&format!(" · 编码 {encoder}"));
        } else if let Some(codec) = self.playback.encoder {
            line.push_str(&format!(" · 编码 {}", codec.label()));
        }
        if let Some(codec) = self.playback.decoder {
            line.push_str(&format!(" · 解码 {}", codec.hardware_decoder_name()));
        }
        if self.playback.phase == ViewerPhase::Live {
            line.push_str(&format!(
                " · {} FPS · {} kbps · 解码及绘制 {}",
                self.playback.fps,
                self.playback.kbps,
                self.playback
                    .decode_present_ms
                    .map_or("—".into(), |ms| format!("{ms} ms")),
            ));
        }
        if let Some(path) = self.playback.route {
            line.push_str(" · ");
            line.push_str(route_label(path));
        }
        if let Some(rtt) = self.playback.rtt_ms {
            line.push_str(&format!(" · RTT {rtt} ms"));
        }
        line
    }

    pub(crate) fn diagnostic(&self) -> ServiceDiagnostic {
        let mut active = match self.host_encoder_name() {
            Some(encoder) => format!("被控 1/1 · 编码 {encoder}"),
            None if self.encoder.is_some() => {
                format!("被控 1/1 · 编码 {}", self.encoder.unwrap().label())
            }
            None if self.viewer.is_some() => "被控 1/1 · 正在准备".into(),
            None if self.host_enabled => {
                format!("总开关已开启 · 允许 {} 台设备 · 被控 0/1", self.allowed.len())
            }
            None if !self.allowed.is_empty() => {
                format!("总开关已关闭 · 保留 {} 台白名单设备", self.allowed.len())
            }
            None => "总开关已关闭".into(),
        };
        if let Some(path) = self.host_route {
            active.push_str(" · ");
            active.push_str(route_label(path));
        }
        ServiceDiagnostic {
            slot: ServiceSlot {
                name: "桌面串流",
                status: format!("{active} · {}", self.media_line()),
            },
            error: self.error.clone(),
        }
    }

    #[cfg(any(windows, test))]
    fn issue(&mut self, issue: Option<StreamIssue>) {
        self.error = sync_error(
            self.error.as_ref(),
            issue.map(|issue| issue_text(issue).to_owned()),
        );
    }
}

fn route_label(path: MemberPathKind) -> &'static str {
    match path {
        MemberPathKind::Direct => "直连",
        MemberPathKind::Relay => "中继",
    }
}

fn issue_text(issue: StreamIssue) -> &'static str {
    match issue {
        StreamIssue::Denied => "桌面串流未获授权或权限已撤销",
        StreamIssue::Busy => "被控设备已有观看者",
        StreamIssue::Interrupted => "桌面串流中断或超时",
        StreamIssue::Hardware => "所选编码的硬件路径不可用；请检查媒体组件、显卡和驱动",
        StreamIssue::InvalidMedia => "串流编码或首个关键帧无效",
        StreamIssue::HostFailed => "被控设备采集或远控失败；请查看被控端诊断",
        StreamIssue::Connection => "无法连接桌面串流",
        StreamIssue::Window => "无法打开或绘制观看窗口",
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Panel {
    peer: Signal<Option<String>>,
    codec: Signal<Codec>,
    open_requested_at: Signal<Option<u64>>,
}

impl Panel {
    pub(crate) fn new() -> Self {
        Self {
            peer: signal(None),
            codec: signal(Codec::Av1),
            open_requested_at: signal(None),
        }
    }

    pub(crate) fn render(self, ui: Ui) -> AnyElement {
        let peers = computed(move || {
            ui.state.with(|state| {
                state
                    .devices
                    .iter()
                    .filter(|device| !device.own)
                    .cloned()
                    .collect::<Vec<_>>()
            })
        });
        let current = computed(move || {
            self.peer
                .get()
                .filter(|id| peers.with(|peers| peers.iter().any(|peer| &peer.id == id)))
        });
        let open = computed(move || ui.state.with(|state| state.desktop_stream.open()));
        let opening = computed(move || {
            self.open_requested_at.get().is_some_and(|requests| {
                ui.state.with(|state| state.desktop_stream.open_requests == requests)
            })
        });
        let host_enabled =
            computed(move || ui.state.with(|state| state.desktop_stream.host_enabled));
        let host_line = computed(move || {
            ui.state.with(|state| {
                let stream = &state.desktop_stream;
                if let Some(viewer) = &stream.viewer {
                    format!("正在被观看 · {}", crate::peer_label(&state.devices, viewer))
                } else if !stream.host_enabled {
                    if stream.allowed.is_empty() {
                        "总开关已关闭".into()
                    } else {
                        format!("总开关已关闭 · 已保留 {} 台白名单设备", stream.allowed.len())
                    }
                } else if !stream.host_ready {
                    "总开关已开启 · 正在准备本机采集".into()
                } else if stream.allowed.is_empty() {
                    "总开关已开启 · 尚未授权成员".into()
                } else {
                    format!("总开关已开启 · 等待 {} 台获准设备连接", stream.allowed.len())
                }
            })
        });
        let selected_codec = computed(move || {
            ui.state
                .with(|state| state.desktop_stream.playback.codec)
                .unwrap_or_else(|| self.codec.get())
        });
        let codecs = [Codec::Av1, Codec::Hevc, Codec::H264].into_iter().fold(
            view().flex_row().flex_wrap().gap_2(),
            |row, codec| {
                row.child(control(
                    move || {
                        if selected_codec.get() == codec {
                            format!("{} · 已选", codec.label())
                        } else {
                            codec.label().to_owned()
                        }
                    },
                    move || {
                        self.codec.set(codec);
                        if open.get_untracked() || opening.get_untracked() {
                            ui.send(node::Action::DesktopStream(Action::Switch(codec)));
                        }
                    },
                ))
            },
        );
        view()
            .gap_3()
            .child(text("被控端").text_size(px(20.0)))
            .child(control(
                move || {
                    if host_enabled.get() {
                        "允许远程串流本机 · 已开启"
                    } else {
                        "允许远程串流本机 · 已关闭"
                    }
                },
                move || {
                    ui.send(node::Action::DesktopStream(Action::HostEnabled(
                        !host_enabled.get_untracked(),
                    )));
                },
            ))
            .child(text(move || host_line.get()))
            .child(each(
                peers,
                |peer| peer.id.clone(),
                move |peer, _| {
                    let allowed = computed(move || {
                        peer.with(|peer| {
                            ui.state
                                .with(|state| state.desktop_stream.allowed.contains(&peer.id))
                        })
                    });
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(text(move || {
                            peer.with(|peer| {
                                crate::name_and_short_id(&peer.id, peer.display_name.as_deref())
                            })
                        }))
                        .child(control(
                            move || {
                                if allowed.get() {
                                    "立即撤权"
                                } else {
                                    "开启被控授权"
                                }
                            },
                            move || {
                                ui.send(node::Action::DesktopStream(Action::Access(
                                    peer.with_untracked(|peer| peer.id.clone()),
                                    !allowed.get_untracked(),
                                )));
                            },
                        ))
                        .into_element()
                },
            ))
            .child(text("观看端").text_size(px(20.0)))
            .child(text(move || {
                ui.state.with(|state| state.desktop_stream.media_line())
            }))
            .child(when(
                move || !open.get(),
                move || {
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap_2()
                        .child(each(
                            peers,
                            |peer| peer.id.clone(),
                            move |peer, _| {
                                control(
                                    move || {
                                        peer.with(|peer| {
                                            let name = crate::name_and_short_id(
                                                &peer.id,
                                                peer.display_name.as_deref(),
                                            );
                                            if current
                                                .with(|current| current.as_ref() == Some(&peer.id))
                                            {
                                                format!("{name} · 已选")
                                            } else {
                                                name
                                            }
                                        })
                                    },
                                    move || {
                                        self.peer
                                            .set(Some(peer.with_untracked(|peer| peer.id.clone())))
                                    },
                                )
                            },
                        ))
                        .into_element()
                },
            ))
            .child(codecs)
            .child(when(
                move || open.get(),
                || text("观看窗口：F11 切换全屏，Ctrl+Alt+~ 显示或收起控制条"),
            ))
            .child(when(
                move || open.get() || current.with(Option::is_some),
                move || {
                    control(
                        move || {
                            if open.get() {
                                "关闭观看窗口"
                            } else {
                                "打开观看窗口"
                            }
                        },
                        move || {
                            let action = if open.get_untracked() {
                                Action::Close
                            } else if !opening.get_untracked()
                                && let Some(peer) = current.get_untracked()
                            {
                                self.open_requested_at.set(Some(ui.state.with_untracked(|state| {
                                    state.desktop_stream.open_requests
                                })));
                                Action::Open(peer, self.codec.get_untracked())
                            } else {
                                return;
                            };
                            ui.send(node::Action::DesktopStream(action));
                        },
                    )
                },
            ))
            .into_element()
    }
}

#[cfg(windows)]
mod windows {
    use std::{sync::Arc, time::Instant};

    use miopunch_native_probe::{
        desktop_stream_experiment::{PlaybackStatus, WindowsMedia},
        native_client::{ClientError, NativeClient},
    };
    use tokio::{sync::watch, task::JoinHandle};

    use super::*;

    #[derive(Default)]
    pub(crate) struct Controller {
        media: Option<WindowsMedia>,
        running: Option<Running>,
        playback: PlaybackStatus,
        action_issue: Option<(Instant, StreamIssue)>,
        open_requests: u64,
        restore_failed: bool,
    }

    struct Running {
        peer: String,
        request: watch::Sender<Option<Codec>>,
        task: JoinHandle<()>,
    }

    impl Controller {
        pub(crate) async fn perform(&mut self, client: Arc<NativeClient>, action: Action) {
            self.reap().await;
            if matches!(action, Action::Open(..)) {
                self.open_requests += 1;
            }
            self.action_issue = self.apply(client, action).await.err().map(|error| {
                let issue = StreamIssue::from_error(&error);
                eprintln!("MioCube desktop stream action failed: {error}");
                (Instant::now(), issue)
            });
        }

        fn media(&mut self) -> Result<&WindowsMedia, ClientError> {
            if self.media.is_none() {
                self.media = Some(WindowsMedia::installed()?);
            }
            Ok(self.media.as_ref().unwrap())
        }

        pub(crate) async fn restore_host(&mut self, client: &NativeClient) {
            let status = client.desktop_stream_status();
            if !status.enabled || status.host_ready || self.restore_failed {
                return;
            }
            let result = async {
                let host = self.media()?.capture_host(None)?;
                client.restore_desktop_stream_host(host).await
            }
            .await;
            if let Err(error) = result {
                let issue = StreamIssue::from_error(&error);
                eprintln!("MioCube desktop stream host restore failed: {error}");
                self.action_issue = Some((Instant::now(), issue));
                self.restore_failed = true;
            }
        }

        async fn apply(
            &mut self,
            client: Arc<NativeClient>,
            action: Action,
        ) -> Result<(), ClientError> {
            match action {
                Action::HostEnabled(true) => {
                    self.restore_failed = false;
                    let host = self.media()?.capture_host(None)?;
                    client
                        .set_desktop_stream_host_enabled(true, Some(host))
                        .await?;
                }
                Action::HostEnabled(false) => {
                    self.restore_failed = false;
                    client.set_desktop_stream_host_enabled(false, None).await?;
                }
                Action::Access(peer, allowed) => {
                    client
                        .set_desktop_stream_member_allowed(peer.parse()?, allowed)
                        .await?;
                }
                Action::Open(peer, codec) if self.running.is_none() => {
                    let member = peer.parse()?;
                    let media = self.media()?.clone();
                    let (request, changed) = watch::channel(Some(codec));
                    self.playback = PlaybackStatus::default();
                    let playback = self.playback.clone();
                    let task = tokio::spawn(async move {
                        if let Err(error) =
                            media.run_viewer(&client, member, changed, playback).await
                        {
                            eprintln!("MioCube desktop viewer stopped: {error}");
                        }
                    });
                    self.running = Some(Running {
                        peer,
                        request,
                        task,
                    });
                }
                Action::Switch(codec) => {
                    if let Some(running) = &self.running {
                        running.request.send_replace(Some(codec));
                    }
                }
                Action::Close => self.close().await,
                Action::Open(..) => {}
            }
            Ok(())
        }

        async fn reap(&mut self) {
            if self
                .running
                .as_ref()
                .is_some_and(|running| running.task.is_finished())
            {
                self.close().await;
            }
        }

        pub(crate) async fn close(&mut self) {
            if let Some(running) = self.running.take() {
                let _ = running.request.send(None);
                if let Err(error) = running.task.await {
                    eprintln!("MioCube desktop viewer task failed: {error}");
                    self.action_issue = Some((Instant::now(), StreamIssue::Window));
                }
            }
        }

        pub(crate) async fn snapshot(
            &mut self,
            client: &NativeClient,
            prev: &ViewState,
        ) -> ViewState {
            self.reap().await;
            let host = client.desktop_stream_status();
            let playback = self.playback.snapshot();
            let mut view = ViewState {
                host_enabled: host.enabled,
                host_ready: host.host_ready,
                allowed: host
                    .allowed
                    .into_iter()
                    .map(|peer| peer.to_string())
                    .collect(),
                viewer: host.viewer.map(|peer| peer.to_string()),
                encoder: host.encoder,
                encoder_backend: host.encoder_backend,
                host_route: host.route,
                viewing: self.running.as_ref().map(|running| running.peer.clone()),
                open_requests: self.open_requests,
                error: prev.error.clone(),
                playback,
            };
            let latest = [
                self.action_issue,
                view.playback.last_issue_at.zip(view.playback.last_issue),
                host.last_issue_at.zip(host.last_issue),
            ]
            .into_iter()
            .flatten()
            .max_by_key(|(at, _)| *at);
            view.issue(latest.map(|(_, issue)| issue));
            view
        }
    }
}

#[cfg(windows)]
pub(crate) use windows::Controller;

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Mutex, OnceLock},
        time::{Duration, SystemTime},
    };

    use nsh_core::{
        ApproxTextEngine, Core, EventKind, EventPayload, MountItem, Points, Size,
        element::{self, Root},
        time::Clock,
    };

    use crate::{
        Tab, diagnostics,
        node::{Snapshot, Stage, Worker},
        ui_refresh_tests::find_press_node,
    };

    use super::*;

    const PEER: &str = "0123456789ab789";

    static ACTIONS: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<node::Action>>> =
        Mutex::new(None);

    #[component]
    fn StreamDuringRefresh() -> impl IntoElement {
        static WORKER: OnceLock<Worker> = OnceLock::new();
        let initial = Snapshot {
            stage: Stage::Ready,
            devices: vec![node::Device {
                id: PEER.into(),
                display_name: Some("测试桌面".into()),
                own: false,
                administrator: false,
            }],
            ..Default::default()
        };
        let ui = Ui {
            worker: WORKER.get_or_init(|| {
                let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
                *ACTIONS.lock().unwrap() = Some(receiver);
                Worker {
                    sender,
                    state: Arc::new(Mutex::new(Snapshot::default())),
                    #[cfg(windows)]
                    active_client: Default::default(),
                }
            }),
            owner: Owner::current(),
            state: signal(initial),
            draft: signal(String::new()),
            initial_alias: signal(String::new()),
            alias_edit: signal(None),
            message: signal(String::new()),
            tab: signal(Tab::Devices),
            confirmation: signal(None),
            desktop_input: crate::desktop_input::Panel::new(),
            desktop_stream: Panel::new(),
            links: crate::links::Panel::new(),
            #[cfg(target_os = "android")]
            recovery_exported: signal(false),
        };
        let tick = std::cell::Cell::new(0);
        element::set_interval(Duration::from_secs(1), move || {
            tick.set(tick.get() + 1);
            ui.state.update(|state| {
                let stream = &mut state.desktop_stream;
                if tick.get() == 1 {
                    state.devices[0].display_name = Some("已重命名桌面".into());
                    stream.host_enabled = true;
                    stream.host_ready = true;
                    stream.allowed.insert(state.devices[0].id.clone());
                } else {
                    stream.open_requests += 1;
                    stream.viewing = Some(state.devices[0].id.clone());
                    stream.viewer = Some(state.devices[0].id.clone());
                    stream.encoder = Some(Codec::Av1);
                    stream.encoder_backend = Some(EncoderBackend::Nvenc);
                    stream.playback = ViewerStatus {
                        phase: ViewerPhase::Live,
                        codec: Some(Codec::Hevc),
                        encoder: Some(Codec::Hevc),
                        encoder_backend: Some(EncoderBackend::Qsv),
                        decoder: Some(Codec::Hevc),
                        fps: 57,
                        kbps: 1200,
                        decode_present_ms: Some(16),
                        route: Some(MemberPathKind::Direct),
                        rtt_ms: Some(23),
                        ..Default::default()
                    };
                    stream.issue(Some(StreamIssue::Interrupted));
                }
            });
        });
        ui.screen_region()
    }

    #[test]
    fn desktop_stream_tab_preserves_selection_and_exports_live_diagnostics() {
        let clock = Clock::manual(SystemTime::UNIX_EPOCH);
        let _clock = clock.enter();
        let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.), Points(760.)));
        core.mount_root(&Root::of::<StreamDuringRefresh>());
        let initial = core.commit().unwrap();
        let [tab, clipboard, copy] = ["桌面串流", "剪贴板", "复制诊断摘要"]
            .map(|label| find_press_node(&initial.items, label));
        assert!(core.component_event(tab, EventKind::Press, &EventPayload::None));
        let panel = core.commit().unwrap();
        let [master, allow, peer, hevc, h264] = [
            "允许远程串流本机 · 已关闭",
            "开启被控授权",
            "测试桌面 · 0123456789ab",
            "HEVC",
            "H.264",
        ]
        .map(|label| find_press_node(&panel.items, label));
        for node in [master, allow, peer, hevc] {
            assert!(core.component_event(node, EventKind::Press, &EventPayload::None));
        }
        let selected = core.commit().unwrap();
        let open = find_press_node(&selected.items, "打开观看窗口");
        core.run_component_tasks();
        clock.advance_to(clock.now() + Duration::from_secs(1));
        core.run_component_tasks();
        let refreshed = core.commit().unwrap();
        for label in [
            "允许远程串流本机 · 已开启",
            "已重命名桌面 · 0123456789ab · 已选",
            "立即撤权",
        ] {
            assert!(
                refreshed
                    .items
                    .iter()
                    .any(|item| matches!(item, MountItem::Text { text, .. } if text.text == label))
            );
        }
        assert!(!refreshed.items.iter().any(|item| matches!(item,
            MountItem::Delete { id } | MountItem::Remove { id } if [master, peer, hevc, allow, open].contains(id))));
        assert!(core.component_event(open, EventKind::Press, &EventPayload::None));
        assert!(core.component_event(h264, EventKind::Press, &EventPayload::None));
        let switching = core.commit().unwrap();
        assert!(
            switching.items.iter().any(|item| matches!(item, MountItem::Text { text, .. }
                if text.text == "H.264 · 已选"))
        );

        clock.advance_to(clock.now() + Duration::from_secs(1));
        core.run_component_tasks();
        let live = core.commit().unwrap();
        assert!(
            live.items
                .iter()
                .any(|item| matches!(item, MountItem::Text { text, .. }
            if text.text.contains("57 FPS · 1200 kbps · 解码及绘制 16 ms · 直连 · RTT 23 ms")))
        );
        assert!(
            live.items
                .iter()
                .any(|item| matches!(item, MountItem::Text { text, .. }
            if text.text == "关闭观看窗口"))
        );
        assert!(
            live.items
                .iter()
                .any(|item| matches!(item, MountItem::Text { text, .. }
            if text.text == "HEVC · 已选"))
        );
        for node in [master, hevc, allow, open, clipboard] {
            assert!(core.component_event(node, EventKind::Press, &EventPayload::None));
        }
        core.commit();
        assert!(core.component_event(copy, EventKind::Press, &EventPayload::None));
        let copied = core.commit().unwrap();
        assert!(
            copied
                .items
                .iter()
                .any(|item| matches!(item, MountItem::Command { command, .. }
            if {
                let text = format!("{command:?}");
                text.contains("解码 hevc/d3d11va")
                    && text.contains("编码 av1_nvenc")
                    && text.contains("编码 hevc_qsv")
            }))
        );
        let mut actions = ACTIONS.lock().unwrap();
        let actions = actions.as_mut().unwrap();
        assert!(matches!(
            actions.try_recv().unwrap(),
            node::Action::DesktopStream(Action::HostEnabled(true))
        ));
        assert!(matches!(
            actions.try_recv().unwrap(),
            node::Action::DesktopStream(Action::Access(peer, true)) if peer == PEER
        ));
        assert!(matches!(
            actions.try_recv().unwrap(),
            node::Action::DesktopStream(Action::Open(peer, Codec::Hevc)) if peer == PEER
        ));
        assert!(matches!(
            actions.try_recv().unwrap(),
            node::Action::DesktopStream(Action::Switch(Codec::H264))
        ));
        assert!(matches!(
            actions.try_recv().unwrap(),
            node::Action::DesktopStream(Action::HostEnabled(false))
        ));
        assert!(matches!(
            actions.try_recv().unwrap(),
            node::Action::DesktopStream(Action::Switch(Codec::Hevc))
        ));
        assert!(matches!(
            actions.try_recv().unwrap(),
            node::Action::DesktopStream(Action::Access(peer, false)) if peer == PEER
        ));
        assert!(matches!(
            actions.try_recv().unwrap(),
            node::Action::DesktopStream(Action::Close)
        ));
    }

    #[component]
    fn RestoredStreamPanel() -> impl IntoElement {
        static WORKER: OnceLock<Worker> = OnceLock::new();
        let mut initial = Snapshot {
            stage: Stage::Ready,
            devices: vec![node::Device {
                id: PEER.into(),
                display_name: Some("远端桌面".into()),
                own: false,
                administrator: false,
            }],
            ..Default::default()
        };
        initial.desktop_stream.host_enabled = true;
        initial.desktop_stream.host_ready = true;
        initial.desktop_stream.allowed.insert(PEER.into());
        let ui = Ui {
            worker: WORKER.get_or_init(|| {
                let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
                Worker {
                    sender,
                    state: Arc::new(Mutex::new(Snapshot::default())),
                    #[cfg(windows)]
                    active_client: Default::default(),
                }
            }),
            owner: Owner::current(),
            state: signal(initial),
            draft: signal(String::new()),
            initial_alias: signal(String::new()),
            alias_edit: signal(None),
            message: signal(String::new()),
            tab: signal(Tab::DesktopStream),
            confirmation: signal(None),
            desktop_input: crate::desktop_input::Panel::new(),
            desktop_stream: Panel::new(),
            links: crate::links::Panel::new(),
            #[cfg(target_os = "android")]
            recovery_exported: signal(false),
        };
        element::set_interval(Duration::from_secs(1), move || {
            ui.state.update(|state| {
                // Turning master toggle OFF preserves the saved member allowlist.
                state.desktop_stream.host_enabled = false;
                state.desktop_stream.host_ready = false;
            });
        });
        ui.screen_region()
    }

    #[test]
    fn desktop_stream_restored_host_renders_on_startup_and_preserves_allowlist_when_toggled_off() {
        let clock = Clock::manual(SystemTime::UNIX_EPOCH);
        let _clock = clock.enter();
        let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.), Points(760.)));
        core.mount_root(&Root::of::<RestoredStreamPanel>());
        let restored = core.commit().unwrap();
        for expected in [
            "允许远程串流本机 · 已开启",
            "总开关已开启 · 等待 1 台获准设备连接",
            "立即撤权",
        ] {
            assert!(
                restored
                    .items
                    .iter()
                    .any(|item| matches!(item, MountItem::Text { text, .. } if text.text == expected)),
                "missing {expected} on startup restored panel"
            );
        }
        let revoke = find_press_node(&restored.items, "立即撤权");
        core.run_component_tasks();
        clock.advance_to(clock.now() + Duration::from_secs(1));
        core.run_component_tasks();
        let toggled_off = core.commit().unwrap();
        for expected in [
            "允许远程串流本机 · 已关闭",
            "总开关已关闭 · 已保留 1 台白名单设备",
        ] {
            assert!(
                toggled_off
                    .items
                    .iter()
                    .any(|item| matches!(item, MountItem::Text { text, .. } if text.text == expected)),
                "missing {expected} after master toggle off"
            );
        }
        assert!(
            !toggled_off.items.iter().any(|item| matches!(
                item,
                MountItem::Delete { id } | MountItem::Remove { id } if *id == revoke
            )),
            "turning master toggle off must preserve per-member allowlist button"
        );
    }

    #[test]
    fn desktop_stream_summary_omits_peer_ids_and_runtime_paths() {
        let mut snapshot = Snapshot::default();
        snapshot
            .desktop_stream
            .allowed
            .insert("private-peer-id".into());
        snapshot.desktop_stream.viewer = Some("private-peer-id".into());
        snapshot.desktop_stream.issue(Some(StreamIssue::Hardware));
        snapshot.last_error = diagnostics::record_error(
            r"media runtime C:\private\bridge.dll token=PRIVATE_CREDENTIAL",
        );
        let text = diagnostics::Summary::from_snapshot(&snapshot).to_clipboard_text();
        assert!(text.contains("桌面串流 被控 1/1"));
        assert!(text.contains("[本地路径]"));
        for forbidden in ["private-peer-id", "bridge.dll", "PRIVATE_CREDENTIAL"] {
            assert!(!text.contains(forbidden), "{text}");
        }
    }
}

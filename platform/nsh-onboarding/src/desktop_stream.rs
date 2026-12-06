use std::collections::BTreeSet;

use miopunch_native_probe::{
    desktop_stream_experiment::{
        Codec, EncodeResolutionCap, EncoderBackend, HostDisplayMode, MaxBitrate, StreamIssue,
        TargetFps, ViewerPhase, ViewerPrefs, ViewerStatus, display_routing::display_label,
        viewer_overlay::{constant_fps_label, immersive_keys_label},
    },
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
    Open(String, ViewerPrefs),
    UpdatePrefs(ViewerPrefs),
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
    prefs: ViewerPrefs,
    prefs_revision: u64,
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
        if let Some(active) = self.playback.displays.active_display_id
            && let Some(display) = self
                .playback
                .displays
                .displays
                .iter()
                .find(|display| display.id == active)
        {
            line.push_str(" · ");
            line.push_str(&display_label(display));
        }
        if let Some(path) = self.playback.route {
            line.push_str(" · ");
            line.push_str(route_label(path));
        }
        if let Some(rtt) = self.playback.rtt_ms {
            line.push_str(&format!(" · RTT {rtt} ms"));
        }
        if self.playback.media_resets > 0 {
            line.push_str(&format!(" · 流重置 {}", self.playback.media_resets));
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
                format!(
                    "总开关已开启 · 允许 {} 台设备 · 被控 0/1",
                    self.allowed.len()
                )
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
        StreamIssue::NoDisplay => "被控端当前没有可用的活动显示器",
    }
}

fn resolution_label(cap: EncodeResolutionCap) -> &'static str {
    match cap {
        EncodeResolutionCap::Original => "原画",
        EncodeResolutionCap::P1440 => "1440p",
        EncodeResolutionCap::P1080 => "1080p",
        EncodeResolutionCap::P720 => "720p",
    }
}

fn fps_label(fps: TargetFps) -> &'static str {
    match fps {
        TargetFps::Fps30 => "30 FPS",
        TargetFps::Fps60 => "60 FPS",
        TargetFps::Fps120 => "120 FPS",
    }
}

fn bitrate_label(bitrate: MaxBitrate) -> &'static str {
    match bitrate {
        MaxBitrate::Auto => "自动",
        MaxBitrate::Mbps3 => "3 Mbps",
        MaxBitrate::Mbps5 => "5 Mbps",
        MaxBitrate::Mbps10 => "10 Mbps",
        MaxBitrate::Mbps20 => "20 Mbps",
        MaxBitrate::Mbps30 => "30 Mbps",
        MaxBitrate::Mbps50 => "50 Mbps",
    }
}

fn selected_label(base: &str, selected: bool) -> String {
    if selected {
        format!("{base} · 已选")
    } else {
        base.to_owned()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Panel {
    peer: Signal<Option<String>>,
    pending_prefs: Signal<Option<(u64, ViewerPrefs)>>,
    open_requested_at: Signal<Option<u64>>,
}

impl Panel {
    pub(crate) fn new() -> Self {
        Self {
            peer: signal(None),
            pending_prefs: signal(None),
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
                ui.state
                    .with(|state| state.desktop_stream.open_requests == requests)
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
                        format!(
                            "总开关已关闭 · 已保留 {} 台白名单设备",
                            stream.allowed.len()
                        )
                    }
                } else if !stream.host_ready {
                    "总开关已开启 · 正在准备本机采集".into()
                } else if stream.allowed.is_empty() {
                    "总开关已开启 · 尚未授权成员".into()
                } else {
                    format!(
                        "总开关已开启 · 等待 {} 台获准设备连接",
                        stream.allowed.len()
                    )
                }
            })
        });
        let effective_prefs = computed(move || {
            let (revision, saved) = ui.state.with(|state| {
                (
                    state.desktop_stream.prefs_revision,
                    state.desktop_stream.prefs,
                )
            });
            match self.pending_prefs.get() {
                Some((pending_rev, pending)) if pending_rev == revision => pending,
                _ => saved,
            }
        });
        let apply_pref = move |mutate: fn(&mut ViewerPrefs)| {
            let revision = ui
                .state
                .with_untracked(|state| state.desktop_stream.prefs_revision);
            let mut next = effective_prefs.get_untracked();
            mutate(&mut next);
            self.pending_prefs.set(Some((revision, next)));
            ui.send(node::Action::DesktopStream(Action::UpdatePrefs(next)));
        };

        let codecs = [Codec::Av1, Codec::Hevc, Codec::H264].into_iter().fold(
            view().flex_row().flex_wrap().items_center().gap_2(),
            |row, codec| {
                row.child(control(
                    move || selected_label(codec.label(), effective_prefs.get().codec == codec),
                    move || {
                        let revision = ui
                            .state
                            .with_untracked(|state| state.desktop_stream.prefs_revision);
                        let mut next = effective_prefs.get_untracked();
                        next.codec = codec;
                        self.pending_prefs.set(Some((revision, next)));
                        ui.send(node::Action::DesktopStream(Action::UpdatePrefs(next)));
                    },
                ))
            },
        );

        let resolutions = [
            EncodeResolutionCap::Original,
            EncodeResolutionCap::P1440,
            EncodeResolutionCap::P1080,
            EncodeResolutionCap::P720,
        ]
        .into_iter()
        .fold(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(text("分辨率上限")),
            |row, cap| {
                row.child(control(
                    move || {
                        selected_label(
                            resolution_label(cap),
                            effective_prefs.get().resolution_cap == cap,
                        )
                    },
                    move || {
                        let revision = ui
                            .state
                            .with_untracked(|state| state.desktop_stream.prefs_revision);
                        let mut next = effective_prefs.get_untracked();
                        next.resolution_cap = cap;
                        self.pending_prefs.set(Some((revision, next)));
                        ui.send(node::Action::DesktopStream(Action::UpdatePrefs(next)));
                    },
                ))
            },
        );

        // Host display resolution policy, independent of the encode cap above.
        let host_modes = [HostDisplayMode::KeepHost, HostDisplayMode::UseClient]
            .into_iter()
            .fold(
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(text("主机分辨率")),
                |row, mode| {
                    row.child(control(
                        move || {
                            selected_label(
                                mode.label(),
                                effective_prefs.get().host_display_mode == mode,
                            )
                        },
                        move || {
                            let revision = ui
                                .state
                                .with_untracked(|state| state.desktop_stream.prefs_revision);
                            let mut next = effective_prefs.get_untracked();
                            next.host_display_mode = mode;
                            self.pending_prefs.set(Some((revision, next)));
                            ui.send(node::Action::DesktopStream(Action::UpdatePrefs(next)));
                        },
                    ))
                },
            );
        let host_displays = computed(move || {
            ui.state
                .with(|state| state.desktop_stream.playback.displays.displays.clone())
        });
        let active_display = computed(move || {
            ui.state
                .with(|state| state.desktop_stream.playback.displays.active_display_id)
        });
        let mode_notice = computed(move || {
            ui.state.with(|state| {
                state
                    .desktop_stream
                    .playback
                    .displays
                    .mode_notice
                    .clone()
                    .unwrap_or_default()
            })
        });

        let frame_rates = [TargetFps::Fps30, TargetFps::Fps60, TargetFps::Fps120]
            .into_iter()
            .fold(
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(text("目标帧率")),
                |row, fps| {
                    row.child(control(
                        move || {
                            selected_label(fps_label(fps), effective_prefs.get().target_fps == fps)
                        },
                        move || {
                            let revision = ui
                                .state
                                .with_untracked(|state| state.desktop_stream.prefs_revision);
                            let mut next = effective_prefs.get_untracked();
                            next.target_fps = fps;
                            self.pending_prefs.set(Some((revision, next)));
                            ui.send(node::Action::DesktopStream(Action::UpdatePrefs(next)));
                        },
                    ))
                },
            );

        let bitrates = [
            MaxBitrate::Auto,
            MaxBitrate::Mbps3,
            MaxBitrate::Mbps5,
            MaxBitrate::Mbps10,
            MaxBitrate::Mbps20,
            MaxBitrate::Mbps30,
            MaxBitrate::Mbps50,
        ]
        .into_iter()
        .fold(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(text("码率上限")),
            |row, bitrate| {
                row.child(control(
                    move || {
                        selected_label(
                            bitrate_label(bitrate),
                            effective_prefs.get().max_bitrate == bitrate,
                        )
                    },
                    move || {
                        let revision = ui
                            .state
                            .with_untracked(|state| state.desktop_stream.prefs_revision);
                        let mut next = effective_prefs.get_untracked();
                        next.max_bitrate = bitrate;
                        self.pending_prefs.set(Some((revision, next)));
                        ui.send(node::Action::DesktopStream(Action::UpdatePrefs(next)));
                    },
                ))
            },
        );

        let toggles = view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(control(
                move || {
                    if effective_prefs.get().vsync {
                        "垂直同步 · 已开启"
                    } else {
                        "垂直同步 · 已关闭"
                    }
                },
                move || {
                    apply_pref(|prefs| prefs.vsync = !prefs.vsync);
                },
            ))
            .child(control(
                move || {
                    if effective_prefs.get().hide_floating_button {
                        "隐藏悬浮按钮 · 已开启"
                    } else {
                        "隐藏悬浮按钮 · 已关闭"
                    }
                },
                move || {
                    apply_pref(|prefs| {
                        prefs.hide_floating_button = !prefs.hide_floating_button;
                    });
                },
            ))
            .child(control(
                move || immersive_keys_label(effective_prefs.get().immersive_keys),
                move || {
                    apply_pref(|prefs| prefs.immersive_keys = !prefs.immersive_keys);
                },
            ))
            .child(control(
                move || constant_fps_label(effective_prefs.get().constant_fps),
                move || {
                    apply_pref(|prefs| prefs.constant_fps = !prefs.constant_fps);
                },
            ));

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
            .child(resolutions)
            .child(host_modes)
            .child(when(
                move || !mode_notice.with(String::is_empty),
                move || text(move || mode_notice.get()),
            ))
            .child(when(
                move || host_displays.with(|displays| displays.len() > 1),
                move || {
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(text("主机显示器 (Ctrl+Shift+D)"))
                        .child(each(
                            host_displays,
                            |display| display.id,
                            move |display, _| {
                                control(
                                    move || {
                                        display.with(|display| {
                                            selected_label(
                                                &display_label(display),
                                                active_display.get() == Some(display.id),
                                            )
                                        })
                                    },
                                    move || {
                                        let id = display.with_untracked(|display| display.id);
                                        let revision = ui.state.with_untracked(|state| {
                                            state.desktop_stream.prefs_revision
                                        });
                                        let mut next = effective_prefs.get_untracked();
                                        next.display_id = Some(id);
                                        self.pending_prefs.set(Some((revision, next)));
                                        ui.send(node::Action::DesktopStream(Action::UpdatePrefs(
                                            next,
                                        )));
                                    },
                                )
                            },
                        ))
                        .into_element()
                },
            ))
            .child(frame_rates)
            .child(bitrates)
            .child(toggles)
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
                                self.open_requested_at
                                    .set(Some(ui.state.with_untracked(|state| {
                                        state.desktop_stream.open_requests
                                    })));
                                Action::Open(peer, effective_prefs.get_untracked())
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
    use std::{
        path::{Path, PathBuf},
        sync::Arc,
        time::Instant,
    };

    use miopunch_native_probe::{
        desktop_stream_experiment::{
            PlaybackStatus, ViewerPrefsStore, WindowsMedia, recover_display_modes,
        },
        native_client::{ClientError, NativeClient},
    };
    use tokio::{sync::watch, task::JoinHandle};

    use super::*;

    pub(crate) struct Controller {
        data_dir: PathBuf,
        media: Option<WindowsMedia>,
        prefs: ViewerPrefsStore,
        running: Option<Running>,
        playback: PlaybackStatus,
        action_issue: Option<(Instant, StreamIssue)>,
        open_requests: u64,
        restore_failed: bool,
    }

    struct Running {
        peer: String,
        stop: watch::Sender<bool>,
        task: JoinHandle<()>,
    }

    impl Controller {
        pub(crate) fn new(data_dir: &Path) -> Self {
            let prefs = ViewerPrefsStore::open(data_dir.to_path_buf());
            // A crashed host may have left a monitor on a viewer-driven mode.
            match recover_display_modes(data_dir) {
                Ok(0) => {}
                Ok(restored) => {
                    eprintln!("MioCube restored {restored} host display mode(s) after a crash")
                }
                Err(error) => eprintln!("MioCube host display mode recovery failed: {error}"),
            }
            Self {
                data_dir: data_dir.to_path_buf(),
                media: None,
                prefs,
                running: None,
                playback: PlaybackStatus::default(),
                action_issue: None,
                open_requests: 0,
                restore_failed: false,
            }
        }

        pub(crate) fn seed_view(&self, view: &mut ViewState) {
            let (prefs_revision, prefs) = self.prefs.current_with_rev();
            view.prefs = prefs;
            view.prefs_revision = prefs_revision;
        }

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
                let data_dir = self.data_dir.clone();
                let host = self.media()?.capture_host(None, &data_dir)?;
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
                    let data_dir = self.data_dir.clone();
                    let host = self.media()?.capture_host(None, &data_dir)?;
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
                Action::Open(peer, prefs) if self.running.is_none() => {
                    if let Err(error) = self.prefs.set(prefs) {
                        eprintln!("MioCube desktop viewer prefs save failed: {error}");
                    }
                    let member = peer.parse()?;
                    let media = self.media()?.clone();
                    let (stop, stop_rx) = watch::channel(false);
                    self.playback = PlaybackStatus::default();
                    let playback = self.playback.clone();
                    let prefs_store = self.prefs.clone();
                    let task = tokio::spawn(async move {
                        if let Err(error) = media
                            .run_viewer(&client, member, prefs_store, stop_rx, playback)
                            .await
                        {
                            eprintln!("MioCube desktop viewer stopped: {error}");
                        }
                    });
                    self.running = Some(Running { peer, stop, task });
                }
                Action::UpdatePrefs(prefs) => {
                    if let Err(error) = self.prefs.set(prefs) {
                        eprintln!("MioCube desktop viewer prefs save failed: {error}");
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
                let _ = running.stop.send(true);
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
            let (prefs_revision, prefs) = self.prefs.current_with_rev();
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
                prefs,
                prefs_revision,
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
                    // Simulate viewer overlay updating shared prefs & bumping revision
                    // to values distinct from the prior NSH clicks so every control diffs.
                    stream.prefs = ViewerPrefs {
                        codec: Codec::Hevc,
                        resolution_cap: EncodeResolutionCap::P1080,
                        target_fps: TargetFps::Fps30,
                        max_bitrate: MaxBitrate::Mbps20,
                        vsync: true,
                        hide_floating_button: false,
                        host_display_mode: HostDisplayMode::UseClient,
                        display_id: None,
                        immersive_keys: false,
                        constant_fps: false,
                    };
                    stream.prefs_revision += 1;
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
                        media_resets: 2,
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
        let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.), Points(960.)));
        core.mount_root(&Root::of::<StreamDuringRefresh>());
        let initial = core.commit().unwrap();
        let [tab, clipboard, copy] = ["桌面串流", "剪贴板", "复制诊断摘要"]
            .map(|label| find_press_node(&initial.items, label));
        assert!(core.component_event(tab, EventKind::Press, &EventPayload::None));
        let panel = core.commit().unwrap();
        let [
            master,
            allow,
            peer,
            hevc,
            h264,
            p1440,
            fps120,
            mbps30,
            vsync,
            hide_btn,
            immersive_btn,
            constant_btn,
        ] = [
            "允许远程串流本机 · 已关闭",
            "开启被控授权",
            "测试桌面 · 0123456789ab",
            "HEVC",
            "H.264",
            "1440p",
            "120 FPS",
            "30 Mbps",
            "垂直同步 · 已开启",
            "隐藏悬浮按钮 · 已关闭",
            "沉浸热键 · 已关闭",
            "恒定帧率 · 已关闭",
        ]
        .map(|label| find_press_node(&panel.items, label));
        for node in [
            master,
            allow,
            peer,
            hevc,
            p1440,
            fps120,
            mbps30,
            vsync,
            hide_btn,
            immersive_btn,
            constant_btn,
        ] {
            assert!(core.component_event(node, EventKind::Press, &EventPayload::None));
        }
        let selected = core.commit().unwrap();
        for expected in [
            "HEVC · 已选",
            "1440p · 已选",
            "120 FPS · 已选",
            "30 Mbps · 已选",
            "垂直同步 · 已关闭",
            "隐藏悬浮按钮 · 已开启",
            "沉浸热键 · 已开启",
            "恒定帧率 · 已开启",
        ] {
            assert!(
                selected.items.iter().any(
                    |item| matches!(item, MountItem::Text { text, .. } if text.text == expected)
                ),
                "missing optimistic label {expected}"
            );
        }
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
            switching
                .items
                .iter()
                .any(|item| matches!(item, MountItem::Text { text, .. }
                if text.text == "H.264 · 已选"))
        );

        clock.advance_to(clock.now() + Duration::from_secs(1));
        core.run_component_tasks();
        let live = core.commit().unwrap();
        assert!(
            live.items
                .iter()
                .any(|item| matches!(item, MountItem::Text { text, .. }
            if text.text.contains("57 FPS · 1200 kbps · 解码及绘制 16 ms · 直连 · RTT 23 ms · 流重置 2")))
        );
        for expected in [
            "关闭观看窗口",
            "HEVC · 已选",
            "1080p · 已选",
            "30 FPS · 已选",
            "20 Mbps · 已选",
            "跟随观看端 · 已选",
            "垂直同步 · 已开启",
            "隐藏悬浮按钮 · 已关闭",
        ] {
            assert!(
                live.items.iter().any(
                    |item| matches!(item, MountItem::Text { text, .. } if text.text == expected)
                ),
                "missing overlay-synced label {expected}"
            );
        }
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
        // 6 viewer preference updates before opening
        assert!(matches!(
            actions.try_recv().unwrap(),
            node::Action::DesktopStream(Action::UpdatePrefs(p)) if p.codec == Codec::Hevc
        ));
        assert!(matches!(
            actions.try_recv().unwrap(),
            node::Action::DesktopStream(Action::UpdatePrefs(p))
                if p.resolution_cap == EncodeResolutionCap::P1440
        ));
        assert!(matches!(
            actions.try_recv().unwrap(),
            node::Action::DesktopStream(Action::UpdatePrefs(p))
                if p.target_fps == TargetFps::Fps120
        ));
        assert!(matches!(
            actions.try_recv().unwrap(),
            node::Action::DesktopStream(Action::UpdatePrefs(p))
                if p.max_bitrate == MaxBitrate::Mbps30
        ));
        assert!(matches!(
            actions.try_recv().unwrap(),
            node::Action::DesktopStream(Action::UpdatePrefs(p)) if !p.vsync
        ));
        assert!(matches!(
            actions.try_recv().unwrap(),
            node::Action::DesktopStream(Action::UpdatePrefs(p)) if p.hide_floating_button
        ));
        assert!(matches!(
            actions.try_recv().unwrap(),
            node::Action::DesktopStream(Action::UpdatePrefs(p)) if p.immersive_keys
        ));
        assert!(matches!(
            actions.try_recv().unwrap(),
            node::Action::DesktopStream(Action::UpdatePrefs(p)) if p.constant_fps
        ));
        assert!(matches!(
            actions.try_recv().unwrap(),
            node::Action::DesktopStream(Action::Open(peer, p))
                if peer == PEER
                    && p.codec == Codec::Hevc
                    && p.resolution_cap == EncodeResolutionCap::P1440
                    && p.target_fps == TargetFps::Fps120
                    && p.max_bitrate == MaxBitrate::Mbps30
                    && !p.vsync
                    && p.hide_floating_button
                    && p.immersive_keys
                    && p.constant_fps
        ));
        assert!(matches!(
            actions.try_recv().unwrap(),
            node::Action::DesktopStream(Action::UpdatePrefs(p)) if p.codec == Codec::H264
        ));
        assert!(matches!(
            actions.try_recv().unwrap(),
            node::Action::DesktopStream(Action::HostEnabled(false))
        ));
        assert!(matches!(
            actions.try_recv().unwrap(),
            node::Action::DesktopStream(Action::UpdatePrefs(p)) if p.codec == Codec::Hevc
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
        initial.desktop_stream.prefs = ViewerPrefs {
            codec: Codec::Hevc,
            resolution_cap: EncodeResolutionCap::P1080,
            target_fps: TargetFps::Fps120,
            max_bitrate: MaxBitrate::Mbps20,
            vsync: false,
            hide_floating_button: true,
            host_display_mode: Default::default(),
            display_id: None,
            immersive_keys: true,
            constant_fps: true,
        };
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
        let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.), Points(960.)));
        core.mount_root(&Root::of::<RestoredStreamPanel>());
        let restored = core.commit().unwrap();
        for expected in [
            "允许远程串流本机 · 已开启",
            "总开关已开启 · 等待 1 台获准设备连接",
            "立即撤权",
            "HEVC · 已选",
            "1080p · 已选",
            "120 FPS · 已选",
            "20 Mbps · 已选",
            "垂直同步 · 已关闭",
            "隐藏悬浮按钮 · 已开启",
            "沉浸热键 · 已开启",
            "恒定帧率 · 已开启",
        ] {
            assert!(
                restored.items.iter().any(
                    |item| matches!(item, MountItem::Text { text, .. } if text.text == expected)
                ),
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
                toggled_off.items.iter().any(
                    |item| matches!(item, MountItem::Text { text, .. } if text.text == expected)
                ),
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

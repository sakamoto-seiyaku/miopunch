use std::collections::BTreeSet;

use nsh_base::button;

#[cfg(any(test, all(windows, feature = "host-runtime")))]
use crate::diagnostics::sync_error;
#[cfg(any(test, all(windows, feature = "host-runtime")))]
use miocube_types::{
    NodeId,
    desktop_stream::{DisplayDescriptor, DisplayTopology, StreamIssue, ViewerInputIntent},
};
use miocube_types::{
    desktop_stream::{
        AUDIO_VOLUME_STEPS, AudioHostState, Codec, CtrlAltDelOutcome, EncodeResolutionCap,
        EncoderLabel, HostDisplayMode, MaxBitrate, TargetFps, ViewerPhase, ViewerPrefs,
        ViewerPrefsEditId, ViewerPrefsEdits, ViewerPrefsPatch, ViewerStatus,
    },
    links::MemberPathKind,
};
mod labels;
use labels::{
    audio_volume_label, constant_fps_label, display_label, format_host_audio_status,
    host_mute_label, immersive_keys_label, viewer_sound_label,
};
use nsh_core::{
    element::{AnyElement, dynamic, each, when},
    prelude::*,
};

use crate::{
    Ui,
    diagnostics::{DiagnosticError, ServiceDiagnostic, ServiceSlot},
    node,
    ui_icons::{UiIcon, icon_view},
    ui_kit::{self, ButtonVariant, UiPalette},
};

// Keep the press target mounted when its selected state or label changes.
fn preference_chip(
    p: UiPalette,
    state: impl Fn() -> (String, bool) + 'static,
    action: impl Fn() + Copy + 'static,
) -> AnyElement {
    let state = computed(state);
    ui_kit::reactive_chip_toggle_button(
        move || state.get().0.into(),
        move || state.get().1,
        false,
        p,
        action,
    )
    .into_element()
}

fn option_chip(
    p: UiPalette,
    label: impl Into<String>,
    selected: impl Fn() -> bool + 'static,
    action: impl Fn() + Copy + 'static,
) -> AnyElement {
    let label = label.into();
    preference_chip(
        p,
        move || {
            let selected = selected();
            (selected_label(&label, selected), selected)
        },
        action,
    )
}

fn option_row(p: UiPalette, label: &'static str) -> View {
    ui_kit::row_item(p, true)
        .justify_start()
        .gap(px(6.0))
        .py(px(6.0))
        .child(text(label).text_color(p.text_2).text_size(px(12.0)))
}

// Keep the reactive text child as the button's name, as in the existing
// controls: the automation contract includes its exact changing label.
fn control(
    p: UiPalette,
    label: impl IntoReactive<SharedString>,
    action: impl Fn() + 'static,
) -> AnyElement {
    button()
        .h(px(29.0))
        .px(px(11.0))
        .items_center()
        .justify_center()
        .rounded(px(7.0))
        .border_1()
        .border_color(p.border)
        .bg(p.bg_card)
        .text_color(p.text_1)
        .text_size(px(12.5))
        .hover(move |style| {
            style
                .bg(p.accent_soft)
                .border_color(p.accent_border_strong)
        })
        .active(|style| style.opacity(0.85))
        .focus_visible(move |style| style.outline(px(2.0)).outline_color(p.accent))
        .on_press(action)
        .child(text(label))
        .into_element()
}

fn session_control(
    p: UiPalette,
    label: impl IntoReactive<SharedString>,
    is_open: impl Fn() -> bool + Copy + 'static,
    action: impl Fn() + 'static,
) -> AnyElement {
    button()
        .h(px(29.0))
        .px(px(11.0))
        .items_center()
        .justify_center()
        .rounded(px(7.0))
        .bg(move || if is_open() { p.red } else { p.accent })
        .text_color(p.stream_text)
        .text_size(px(12.5))
        .font_weight(FontWeight::MEDIUM)
        .active(|style| style.opacity(0.85))
        .focus_visible(move |style| style.outline(px(2.0)).outline_color(p.accent))
        .on_press(action)
        .child(text(label))
        .into_element()
}

fn stream_heading(p: UiPalette, icon: UiIcon, title: &'static str) -> View {
    view()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(icon_view(icon, 20.0, p.accent))
        .child(
            text(title)
                .text_size(px(14.5))
                .font_weight(FontWeight::SEMIBOLD),
        )
}

#[cfg_attr(not(feature = "host-runtime"), allow(dead_code))]
pub enum Action {
    HostEnabled(bool),
    Access(String, bool),
    DisconnectViewer,
    Open(String),
    #[cfg_attr(not(all(windows, feature = "host-runtime")), allow(dead_code))]
    OpenDisplay {
        peer: String,
        display_index: usize,
        view_only: bool,
    },
    #[cfg(any(test, all(windows, feature = "host-runtime")))]
    OpenViewOnly(NodeId),
    UpdatePrefs(ViewerPrefsPatch),
    UpdatePeerCaps {
        peer: String,
        patch: miocube_types::desktop_stream::PeerStreamCapsPatch,
    },
    EditPrefs(PreferenceEdit),
    SendCtrlAltDel,
    Close,
}

/// Each UI edit owns its reply. Dropping an unexecuted action also wakes its panel.
pub struct PreferenceEdit {
    id: ViewerPrefsEditId,
    patch: ViewerPrefsPatch,
    done: tokio::sync::oneshot::Sender<(ViewerPrefsEditId, Option<(u64, ViewerPrefs)>)>,
}

impl PreferenceEdit {
    #[cfg(all(feature = "host-runtime", any(windows, test)))]
    pub(super) async fn save(
        self,
        store: &miocube_native::desktop_stream::ViewerPrefsStore,
    ) -> std::io::Result<ViewerPrefs> {
        let (id, result) = store.save_edit(self.id, self.patch).await;
        let _ = self.done.send((id, result.as_ref().ok().copied()));
        result.map(|(_, prefs)| prefs)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ViewState {
    host_enabled: bool,
    host_ready: bool,
    allowed: BTreeSet<String>,
    viewer: Option<String>,
    encoder: Option<Codec>,
    encoder_label: Option<EncoderLabel>,
    host_route: Option<MemberPathKind>,
    host_audio_state: Option<AudioHostState>,
    host_muted: bool,
    viewing: Option<String>,
    open_requests: u64,
    prefs: ViewerPrefs,
    peer_caps: std::collections::BTreeMap<String, miocube_types::desktop_stream::PeerStreamCaps>,
    prefs_revision: u64,
    host_mute_revision: u64,
    playback: ViewerStatus,
    error: Option<DiagnosticError>,
}

impl ViewState {
    #[cfg(any(test, all(windows, feature = "host-runtime")))]
    pub(crate) fn complete_open_request(&mut self) {
        self.open_requests = self.open_requests.wrapping_add(1);
    }

    #[cfg(all(feature = "host-runtime", any(windows, test)))]
    pub(crate) fn complete_host_mute(&mut self, applied: Option<bool>) {
        self.host_mute_revision = self.host_mute_revision.wrapping_add(1);
        if let Some(enabled) = applied {
            self.prefs.host_mute_enabled = enabled;
        }
    }

    fn open(&self) -> bool {
        self.viewing.is_some()
    }

    pub(crate) fn viewer(&self) -> Option<&str> {
        self.viewer.as_deref()
    }

    pub(crate) fn viewing(&self) -> Option<&str> {
        self.viewing.as_deref()
    }

    pub(crate) fn playback(&self) -> &ViewerStatus {
        &self.playback
    }

    pub(crate) fn prefs(&self) -> &ViewerPrefs {
        &self.prefs
    }

    pub(crate) fn peer_caps(&self, peer_id: &str) -> miocube_types::desktop_stream::PeerStreamCaps {
        let key = peer_id.trim().to_ascii_lowercase();
        self.peer_caps.get(&key).copied().unwrap_or_default()
    }

    pub(crate) fn set_peer_caps_entry(
        &mut self,
        peer_id: &str,
        caps: miocube_types::desktop_stream::PeerStreamCaps,
    ) {
        let key = peer_id.trim().to_ascii_lowercase();
        let caps = caps.normalized();
        if caps.is_empty() {
            self.peer_caps.remove(&key);
        } else {
            self.peer_caps.insert(key, caps);
        }
    }

    #[allow(dead_code)]
    pub(crate) fn replace_all_peer_caps(
        &mut self,
        map: std::collections::BTreeMap<String, miocube_types::desktop_stream::PeerStreamCaps>,
    ) {
        self.peer_caps = map;
    }

    #[cfg(any(target_os = "android", test))]
    pub(crate) fn set_prefs(&mut self, prefs: ViewerPrefs) {
        self.prefs = prefs.normalized();
    }

    pub(crate) fn host_enabled_state(&self) -> bool {
        self.host_enabled
    }

    pub(crate) fn host_ready_state(&self) -> bool {
        self.host_ready
    }

    pub(crate) fn host_mute_enabled(&self) -> bool {
        self.prefs.host_mute_enabled
    }

    pub(crate) fn host_allowed(&self, peer_id: &str) -> bool {
        self.allowed.contains(peer_id)
    }

    #[cfg(all(test, feature = "host-runtime"))]
    pub(crate) fn host_enabled(&self) -> bool {
        self.host_enabled
    }

    #[cfg(all(feature = "host-runtime", any(windows, test)))]
    pub(crate) fn apply_host_status(
        &mut self,
        dto: miocube_types::host_ipc::DesktopStreamHostStatusDto,
    ) {
        self.host_enabled = dto.enabled;
        self.host_ready = dto.host_ready;
        self.allowed = dto.allowed.into_iter().collect();
        self.viewer = dto.viewer;
        self.encoder = dto.encoder;
        self.encoder_label = dto.encoder_backend;
        self.host_route = dto.route;
        self.host_audio_state = dto.audio_state;
        self.host_muted = dto.host_muted;
        self.prefs.host_mute_enabled = dto.host_mute_enabled;
    }

    fn host_encoder_name(&self) -> Option<&str> {
        self.encoder_label.as_ref().map(EncoderLabel::as_str)
    }

    fn host_audio_line(&self) -> Option<&'static str> {
        format_host_audio_status(self.host_audio_state, self.host_muted)
    }

    fn ctrl_alt_del_line(&self) -> Option<String> {
        let fb = self.playback.ctrl_alt_del_feedback.as_ref()?;
        Some(match fb.outcome {
            CtrlAltDelOutcome::Sent => "已发送 Ctrl+Alt+Del".to_owned(),
            CtrlAltDelOutcome::PolicyBlocked => fb.detail.clone().unwrap_or_else(|| {
                "Ctrl+Alt+Del 被 Windows 策略阻止：请以服务模式安装并启用 SoftwareSASGeneration"
                    .to_owned()
            }),
            CtrlAltDelOutcome::Unavailable => fb
                .detail
                .clone()
                .unwrap_or_else(|| "当前被控端不支持远程发送 Ctrl+Alt+Del".to_owned()),
        })
    }

    pub(crate) fn host_active_viewer(&self) -> Option<&str> {
        self.viewer.as_deref()
    }

    pub(crate) fn viewing_peer(&self) -> Option<&str> {
        self.viewing.as_deref()
    }

    #[cfg(all(test, feature = "host-runtime"))]
    pub(crate) fn set_test_prefs(&mut self, prefs: ViewerPrefs) {
        self.prefs = prefs;
    }

    #[cfg(test)]
    pub(crate) fn set_test_viewing(&mut self, peer: Option<String>) {
        self.viewing = peer;
    }

    #[cfg(test)]
    pub(crate) fn set_test_host_audio(&mut self, state: Option<AudioHostState>, host_muted: bool) {
        self.host_audio_state = state;
        self.host_muted = host_muted;
    }

    #[cfg(test)]
    pub(crate) fn set_test_playback(&mut self, playback: ViewerStatus) {
        self.playback = playback;
    }

    fn media_line(&self, debug: bool) -> String {
        let phase = match self.playback.phase {
            ViewerPhase::Closed => "观看窗口未打开",
            ViewerPhase::Connecting => "正在连接",
            ViewerPhase::WaitingForKeyframe => "等待初始关键帧",
            ViewerPhase::Live => "实时观看",
            ViewerPhase::Reconnecting => "正在恢复 · 保留上一帧",
            ViewerPhase::Switching => "正在切换 · 保留上一帧",
        };
        let mut line = phase.to_owned();
        if !debug {
            if let Some(audio) = format_viewer_audio_line(&self.playback, false) {
                line.push_str(" · ");
                line.push_str(&audio);
            }
            return line;
        }
        if let Some(codec) = self.playback.codec {
            line.push_str(&format!(" · {}", codec.label()));
        }
        if let Some(encoder) = self.playback.encoder_name.as_deref() {
            line.push_str(&format!(" · 编码 {encoder}"));
        } else if let Some(codec) = self.playback.encoder {
            line.push_str(&format!(" · 编码 {}", codec.label()));
        }
        if let Some(name) = &self.playback.decoder_name {
            line.push_str(&format!(" · 解码 {name}"));
        } else if let Some(codec) = self.playback.decoder {
            line.push_str(&format!(" · 解码 {}", codec.label()));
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
        if let Some(audio) = format_viewer_audio_line(&self.playback, true) {
            line.push_str(" · ");
            line.push_str(&audio);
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
        if let Some(host_audio) = self.host_audio_line() {
            active.push_str(" · ");
            active.push_str(host_audio);
        }
        ServiceDiagnostic {
            slot: ServiceSlot {
                name: "桌面串流",
                status: format!("{active} · {}", self.media_line(true)),
            },
            error: self.error.clone(),
        }
    }

    #[cfg(any(test, all(windows, feature = "host-runtime")))]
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

#[cfg(any(test, all(windows, feature = "host-runtime")))]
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

fn fps_label(fps: TargetFps) -> String {
    match fps {
        TargetFps::Fps30 => "30 FPS".to_owned(),
        TargetFps::Fps60 => "60 FPS".to_owned(),
        TargetFps::Fps120 => "120 FPS".to_owned(),
        TargetFps::Custom(v) => format!("{v} FPS"),
    }
}

fn bitrate_label(bitrate: MaxBitrate) -> String {
    match bitrate {
        MaxBitrate::Auto => "自动".to_owned(),
        MaxBitrate::Mbps3 => "3 Mbps".to_owned(),
        MaxBitrate::Mbps5 => "5 Mbps".to_owned(),
        MaxBitrate::Mbps10 => "10 Mbps".to_owned(),
        MaxBitrate::Mbps20 => "20 Mbps".to_owned(),
        MaxBitrate::Mbps30 => "30 Mbps".to_owned(),
        MaxBitrate::Mbps50 => "50 Mbps".to_owned(),
        MaxBitrate::CustomMbps(mbps) => format!("{mbps} Mbps"),
    }
}

fn selected_label(base: &str, selected: bool) -> String {
    if selected {
        format!("{base} · 已选")
    } else {
        base.to_owned()
    }
}

fn format_viewer_audio_line(playback: &ViewerStatus, debug: bool) -> Option<String> {
    if playback.phase == ViewerPhase::Closed {
        return None;
    }
    if !playback.audio_enabled || playback.audio_state == AudioHostState::DisabledByViewer {
        return Some(if playback.host_muted {
            "声音：关（主机已静音）".to_owned()
        } else {
            "声音：关".to_owned()
        });
    }
    if playback.audio_playback_error.is_some() {
        return Some(if playback.host_muted {
            "音频：本地播放异常（仅画面） · 主机已静音".to_owned()
        } else {
            "音频：本地播放异常（仅画面）".to_owned()
        });
    }
    let mut parts = Vec::new();
    match playback.audio_state {
        AudioHostState::AndroidPlaybackCapture => parts.push("音频：Android 播放捕获".to_owned()),
        AudioHostState::LinuxPipeWire => parts.push("音频：PipeWire".to_owned()),
        AudioHostState::ProcessLoopback => {
            parts.push(if playback.host_muted {
                "音频：系统采音（主机已静音）".to_owned()
            } else {
                "音频：系统采音".to_owned()
            });
        }
        AudioHostState::EndpointLoopbackNoMute => {
            parts.push("音频：兼容回环（不静音本机）".to_owned());
        }
        AudioHostState::Unavailable => {
            if playback.phase != ViewerPhase::Live {
                return None;
            }
            parts.push("音频：无输出设备（仅画面）".to_owned());
        }
        AudioHostState::DisabledByViewer => unreachable!(),
    }
    if debug && playback.audio_state != AudioHostState::Unavailable {
        if playback.audio_bitrate_kbps > 0 {
            parts.push(format!("{} kbps", playback.audio_bitrate_kbps));
        }
        if playback.audio_buffer_ms > 0 {
            parts.push(format!("缓冲 {} ms", playback.audio_buffer_ms));
        }
        if playback.audio_jitter_ms > 0 {
            parts.push(format!("抖动 {} ms", playback.audio_jitter_ms));
        }
        if playback.audio_underruns > 0 {
            parts.push(format!("欠载 {}", playback.audio_underruns));
        }
        if playback.audio_non_silent_frames > 0 {
            parts.push(format!("解码帧 {}", playback.audio_non_silent_frames));
        }
    }
    Some(parts.join(" · "))
}

#[derive(Clone, Copy)]
pub(crate) struct Panel {
    peer: Signal<Option<String>>,
    pending_prefs: Signal<ViewerPrefsEdits>,
    confirmed: Signal<Option<(u64, ViewerPrefs)>>,
    pending_host_mute: Signal<Option<(u64, bool)>>,
    open_requested_at: Signal<Option<u64>>,
}

impl Panel {
    pub(crate) fn new() -> Self {
        Self {
            peer: signal(None),
            pending_prefs: signal(ViewerPrefsEdits::default()),
            confirmed: signal(None),
            pending_host_mute: signal(None),
            open_requested_at: signal(None),
        }
    }

    pub(crate) fn select_peer(self, peer: String) {
        self.peer.set(Some(peer));
    }

    pub(crate) fn render(self, ui: Ui) -> AnyElement {
        let p = ui.palette();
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
        let host_mute = computed(move || {
            let (revision, saved) = ui.state.with(|state| {
                let stream = &state.desktop_stream;
                (stream.host_mute_revision, stream.prefs.host_mute_enabled)
            });
            match self.pending_host_mute.get() {
                Some((pending_revision, enabled)) if revision == pending_revision => enabled,
                _ => saved,
            }
        });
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
            // A save receipt can arrive before the next coalesced host snapshot.
            let saved = self
                .confirmed
                .get()
                .filter(|(rev, _)| *rev > revision)
                .map_or(saved, |(_, value)| value);
            self.pending_prefs.with(|edits| edits.effective(saved))
        });
        let apply_patch = move |patch: ViewerPrefsPatch| {
            let mut edits = self.pending_prefs.get_untracked();
            let id = edits.begin(patch);
            self.pending_prefs.set(edits);
            let (done, reply) = tokio::sync::oneshot::channel();
            ui.send(node::Action::DesktopStream(Action::EditPrefs(
                PreferenceEdit { id, patch, done },
            )));
            ui.owner.run(|| {
                spawn(async move {
                    let result = reply.await;
                    nsh_core::element::batch(|| {
                        if let Ok((returned, Some(saved))) = result
                            && returned == id
                            && self
                                .confirmed
                                .get_untracked()
                                .is_none_or(|(rev, _)| rev < saved.0)
                        {
                            self.confirmed.set(Some(saved));
                        }
                        self.pending_prefs.update(|edits| edits.settle(id));
                        if result.is_err() && ui.state.with_untracked(|s| s.scope == ui.scope) {
                            ui.message
                                .set("未收到观看偏好的保存回执，请检查节点状态。".into());
                        }
                    });
                });
            });
        };

        let codecs = [Codec::Av1, Codec::Hevc, Codec::H264].into_iter().fold(
            option_row(p, "编码"),
            |row, codec| {
                row.child(option_chip(
                    p,
                    codec.label(),
                    move || effective_prefs.get().codec == codec,
                    move || apply_patch(ViewerPrefsPatch::Codec(codec)),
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
        .fold(option_row(p, "分辨率上限"), |row, cap| {
            row.child(option_chip(
                p,
                resolution_label(cap),
                move || effective_prefs.get().resolution_cap == cap,
                move || apply_patch(ViewerPrefsPatch::ResolutionCap(cap)),
            ))
        });

        // Host display resolution policy, independent of the encode cap above.
        let host_modes = [HostDisplayMode::KeepHost, HostDisplayMode::UseClient]
            .into_iter()
            .fold(option_row(p, "主机分辨率"), |row, mode| {
                row.child(option_chip(
                    p,
                    mode.label(),
                    move || effective_prefs.get().host_display_mode == mode,
                    move || apply_patch(ViewerPrefsPatch::HostDisplayMode(mode)),
                ))
            });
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
            .fold(option_row(p, "目标帧率"), |row, fps| {
                row.child(option_chip(
                    p,
                    fps_label(fps),
                    move || effective_prefs.get().target_fps == fps,
                    move || apply_patch(ViewerPrefsPatch::TargetFps(fps)),
                ))
            });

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
        .fold(option_row(p, "码率上限"), |row, bitrate| {
            row.child(option_chip(
                p,
                bitrate_label(bitrate),
                move || effective_prefs.get().max_bitrate == bitrate,
                move || apply_patch(ViewerPrefsPatch::MaxBitrate(bitrate)),
            ))
        });

        let toggles = ui_kit::row_item(p, false)
            .justify_start()
            .gap(px(6.0))
            .py(px(6.0))
            .child(preference_chip(
                p,
                move || {
                    let selected = effective_prefs.get().vsync;
                    let label = if selected {
                        "垂直同步 · 已开启"
                    } else {
                        "垂直同步 · 已关闭"
                    };
                    (label.to_owned(), selected)
                },
                move || {
                    apply_patch(ViewerPrefsPatch::Vsync(
                        !effective_prefs.get_untracked().vsync,
                    ));
                },
            ))
            .child(preference_chip(
                p,
                move || {
                    let selected = effective_prefs.get().hide_floating_button;
                    let label = if selected {
                        "隐藏悬浮按钮 · 已开启"
                    } else {
                        "隐藏悬浮按钮 · 已关闭"
                    };
                    (label.to_owned(), selected)
                },
                move || {
                    apply_patch(ViewerPrefsPatch::HideFloatingButton(
                        !effective_prefs.get_untracked().hide_floating_button,
                    ));
                },
            ))
            .child(preference_chip(
                p,
                move || {
                    let selected = effective_prefs.get().immersive_keys;
                    (immersive_keys_label(selected).to_owned(), selected)
                },
                move || {
                    apply_patch(ViewerPrefsPatch::ImmersiveKeys(
                        !effective_prefs.get_untracked().immersive_keys,
                    ));
                },
            ))
            .child(preference_chip(
                p,
                move || {
                    let selected = effective_prefs.get().constant_fps;
                    (constant_fps_label(selected).to_owned(), selected)
                },
                move || {
                    apply_patch(ViewerPrefsPatch::ConstantFps(
                        !effective_prefs.get_untracked().constant_fps,
                    ));
                },
            ));

        let audio_controls = AUDIO_VOLUME_STEPS.into_iter().fold(
            option_row(p, "音频").child(preference_chip(
                p,
                move || {
                    let selected = effective_prefs.get().audio_enabled;
                    (viewer_sound_label(selected).to_owned(), selected)
                },
                move || {
                    apply_patch(ViewerPrefsPatch::AudioEnabled(
                        !effective_prefs.get_untracked().audio_enabled,
                    ));
                },
            )),
            |row, percent| {
                row.child(option_chip(
                    p,
                    audio_volume_label(percent),
                    move || effective_prefs.get().audio_volume_percent == percent,
                    move || apply_patch(ViewerPrefsPatch::AudioVolumePercent(percent)),
                ))
            },
        );
        let media = computed(move || {
            ui.state
                .with(|state| state.desktop_stream.media_line(ui.developer_debug.get()))
        });
        let host_audio_line = computed(move || {
            ui.state.with(|state| {
                state
                    .desktop_stream
                    .host_audio_line()
                    .unwrap_or_default()
                    .to_owned()
            })
        });
        let ctrl_alt_del_feedback = computed(move || {
            ui.state
                .with(|state| state.desktop_stream.ctrl_alt_del_line().unwrap_or_default())
        });

        #[cfg(any(test, all(windows, feature = "host-runtime")))]
        let log_action = Some(when(
            move || ui.developer_debug.get() && crate::diagnostics::log_available(ui),
            move || {
                ui_kit::row_item(p, false)
                    .border_t_1()
                    .border_color(p.border)
                    .justify_start()
                    .child(control(
                        p,
                        move || {
                            ui.state.with(|state| match state.links.log_access() {
                                Some(crate::links::LogAccess::Redacted(_)) => "导出脱敏日志",
                                _ => "打开本次日志",
                            })
                        },
                        move || crate::diagnostics::open_log(ui),
                    ))
            },
        ));
        #[cfg(not(any(test, all(windows, feature = "host-runtime"))))]
        let log_action = None::<AnyElement>;

        view()
            .flex_col()
            .gap(px(16.0))
            .child(
                ui_kit::page_header(
                    "桌面串流",
                    Some("低延迟远程画面观看与被控授权".to_owned()),
                    Some(view().child(dynamic(move || {
                        ui_kit::badge(
                            ui.state.with(|s| s.runtime_mode.badge_label()),
                            ui_kit::Tone::Neutral,
                            ui.palette(),
                        )
                    }))),
                    p,
                )
                .sticky()
                .top(px(0.0))
                .mt(px(-18.0))
                .mx(move || {
                    px(if ui.devices_home.width.get() < 780.0 {
                        -14.0
                    } else {
                        -28.0
                    })
                }),
            )
            .child(
                ui_kit::row_list(p)
                    .child(
                        ui_kit::row_item(p, true)
                            .child(stream_heading(p, UiIcon::Shield, "被控端")),
                    )
                    .child(
                        ui_kit::row_item(p, true)
                            .justify_start()
                            .gap(px(8.0))
                            .child(control(
                                p,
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
                            .child(control(
                                p,
                                move || host_mute_label(host_mute.get()),
                                move || {
                                    let revision = ui.state.with_untracked(|state| {
                                        state.desktop_stream.host_mute_revision
                                    });
                                    let enabled = !host_mute.get_untracked();
                                    self.pending_host_mute.set(Some((revision, enabled)));
                                    ui.send(node::Action::DesktopStream(Action::UpdatePrefs(
                                        ViewerPrefsPatch::HostMuteEnabled(enabled),
                                    )));
                                },
                            )),
                    )
                    .child(
                        ui_kit::row_item(p, false)
                            .justify_start()
                            .text_size(px(12.0))
                            .text_color(p.text_2)
                            .child(text(move || host_line.get()).text_color(p.text_2))
                            .child(when(
                                move || !host_audio_line.with(String::is_empty),
                                move || text(move || host_audio_line.get()),
                            )),
                    )
                    .child(each(
                        peers,
                        |peer| peer.id.clone(),
                        move |peer, _| {
                            let allowed = computed(move || {
                                peer.with(|peer| {
                                    ui.state.with(|state| {
                                        state.desktop_stream.allowed.contains(&peer.id)
                                    })
                                })
                            });
                            ui_kit::row_item(p, false)
                                .border_t_1()
                                .border_color(p.border)
                                .child(text(move || {
                                    peer.with(|peer| {
                                        crate::name_and_short_id(
                                            &peer.id,
                                            peer.display_name.as_deref(),
                                        )
                                    })
                                }))
                                .child(control(
                                    p,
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
                    )),
            )
            .child(
                ui_kit::row_list(p)
                    .child(
                        ui_kit::row_item(p, true)
                            .child(stream_heading(p, UiIcon::Monitor, "观看端")),
                    )
                    .child(
                        view()
                            .px(px(16.0))
                            .py(px(10.0))
                            .gap(px(8.0))
                            .child(when(
                                move || open.get(),
                                move || {
                                    view()
                                        .flex_col()
                                        .gap(px(6.0))
                                        .px(px(14.0))
                                        .py(px(12.0))
                                        .rounded(px(10.0))
                                        .bg(p.stream_bg)
                                        .text_color(p.stream_text)
                                        .child(
                                            text(move || {
                                                ui.state.with(|state| {
                                                    state
                                                        .desktop_stream
                                                        .viewing
                                                        .as_ref()
                                                        .map(|peer| {
                                                            crate::peer_label(&state.devices, peer)
                                                        })
                                                        .unwrap_or_default()
                                                })
                                            })
                                            .font_weight(FontWeight::SEMIBOLD),
                                        )
                                        .child(text(move || media.get()))
                                        .child(
                                            text(move || {
                                                let prefs = effective_prefs.get();
                                                format!(
                                                    "分辨率上限 {} · {}",
                                                    resolution_label(prefs.resolution_cap),
                                                    if prefs.constant_fps {
                                                        "恒定帧率"
                                                    } else {
                                                        "可变帧率"
                                                    },
                                                )
                                            })
                                            .text_color(rgb(0xcbd5e1).to_packed()),
                                        )
                                        .into_element()
                                },
                            ))
                            .child(when(
                                move || !open.get(),
                                move || text(move || media.get()).text_color(p.text_2),
                            ))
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
                                                    p,
                                                    move || {
                                                        peer.with(|peer| {
                                                            let name = crate::name_and_short_id(
                                                                &peer.id,
                                                                peer.display_name.as_deref(),
                                                            );
                                                            if current.with(|current| {
                                                                current.as_ref() == Some(&peer.id)
                                                            }) {
                                                                format!("{name} · 已选")
                                                            } else {
                                                                name
                                                            }
                                                        })
                                                    },
                                                    move || {
                                                        self.peer.set(Some(peer.with_untracked(
                                                            |peer| peer.id.clone(),
                                                        )))
                                                    },
                                                )
                                            },
                                        ))
                                        .into_element()
                                },
                            ))
                            .child(when(
                                move || open.get(),
                                || text("观看窗口：F11 切换全屏，Ctrl+Alt+~ 显示或收起控制条"),
                            ))
                            .child(when(
                                move || open.get() || current.with(Option::is_some),
                                move || {
                                    ui_kit::row_item(p, false)
                                        .justify_start()
                                        .px(px(0.0))
                                        .py(px(0.0))
                                        .gap(px(6.0))
                                        .child(session_control(
                                            p,
                                            move || {
                                                if open.get() {
                                                    "关闭观看窗口"
                                                } else {
                                                    "打开观看窗口"
                                                }
                                            },
                                            move || open.get(),
                                            move || {
                                                let action = if open.get_untracked() {
                                                    Action::Close
                                                } else if !opening.get_untracked()
                                                    && let Some(peer) = current.get_untracked()
                                                {
                                                    self.open_requested_at.set(Some(
                                                        ui.state.with_untracked(|state| {
                                                            state.desktop_stream.open_requests
                                                        }),
                                                    ));
                                                    Action::Open(peer)
                                                } else {
                                                    return;
                                                };
                                                ui.send(node::Action::DesktopStream(action));
                                            },
                                        ))
                                        .child(when(
                                            move || open.get(),
                                            move || {
                                                ui_kit::action_button_sm(
                                                    "发送 Ctrl+Alt+Del",
                                                    ButtonVariant::Secondary,
                                                    p,
                                                    move || {
                                                        ui.send(node::Action::DesktopStream(
                                                            Action::SendCtrlAltDel,
                                                        ));
                                                    },
                                                )
                                            },
                                        ))
                                        .into_element()
                                },
                            ))
                            .child(when(
                                move || !ctrl_alt_del_feedback.with(String::is_empty),
                                move || text(move || ctrl_alt_del_feedback.get()),
                            )),
                    )
                    .child(log_action),
            )
            .child(
                ui_kit::row_list(p)
                    .child(
                        ui_kit::row_item(p, true)
                            .child(text("画质与显示").font_weight(FontWeight::SEMIBOLD)),
                    )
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
                            option_row(p, "主机显示器 (Ctrl+Shift+D)")
                                .child(each(
                                    host_displays,
                                    |display| display.id,
                                    move |display, _| {
                                        preference_chip(
                                            p,
                                            move || {
                                                display.with(|display| {
                                                    let active = active_display.get();
                                                    let selected =
                                                        effective_prefs.get().display_id.or(active)
                                                            == Some(display.id);
                                                    let mut label = display_label(display);
                                                    if active == Some(display.id) && !selected {
                                                        label.push_str(" · 当前画面");
                                                    }
                                                    (selected_label(&label, selected), selected)
                                                })
                                            },
                                            move || {
                                                let id =
                                                    display.with_untracked(|display| display.id);
                                                apply_patch(ViewerPrefsPatch::DisplayId(Some(id)));
                                            },
                                        )
                                    },
                                ))
                                .into_element()
                        },
                    ))
                    .child(frame_rates)
                    .child(bitrates)
                    .child(audio_controls)
                    .child(toggles),
            )
            .into_element()
    }
}

#[cfg(any(test, all(windows, feature = "host-runtime")))]
pub(super) fn should_open_viewer(
    running: bool,
    intent: ViewerInputIntent,
) -> Result<bool, &'static str> {
    match (running, intent) {
        (false, _) => Ok(true),
        (true, ViewerInputIntent::Interactive) => Ok(false),
        // Leave the notification's device detail visible; never raise another session.
        (true, ViewerInputIntent::ViewOnly) => Err("请先关闭当前的远程桌面窗口。"),
    }
}

/// Resolves a 0-based physical thumbnail index to a host `DisplayDescriptor::id`,
/// ordering displays left-to-right, top-to-bottom to match `desktop_input` monitor rects.
#[cfg(any(test, all(windows, feature = "host-runtime")))]
fn resolve_display_id(displays: &[DisplayDescriptor], display_index: usize) -> Option<u32> {
    let mut ordered: Vec<&DisplayDescriptor> = displays.iter().collect();
    ordered.sort_by_key(|display| (display.origin_x, display.origin_y, display.id));
    ordered.get(display_index).map(|display| display.id)
}

/// Consumes a pending display selection once the active session reports its display topology.
#[cfg(any(test, all(windows, feature = "host-runtime")))]
fn take_pending_display_switch(
    pending: &mut Option<(String, usize)>,
    viewing: Option<&str>,
    topology: &DisplayTopology,
) -> Option<u32> {
    let (pending_peer, display_index) = pending.as_ref()?;
    let Some(active_peer) = viewing else {
        *pending = None;
        return None;
    };
    if active_peer != pending_peer {
        *pending = None;
        return None;
    }
    if topology.displays.is_empty() {
        return None;
    }
    let display_index = *display_index;
    *pending = None;
    let target_id = resolve_display_id(&topology.displays, display_index)?;
    if topology.active_display_id == Some(target_id) {
        return None;
    }
    Some(target_id)
}

#[cfg(all(windows, feature = "host-runtime"))]
mod windows {
    use std::{
        future::Future,
        path::{Path, PathBuf},
        pin::Pin,
        sync::Arc,
    };

    use miocube_native::{
        desktop_stream::{
            PlaybackStatus, ViewerCommand, ViewerPrefsStore, WindowsMedia, recover_display_modes,
            recover_host_audio_mute, stream_issue_from_error,
        },
        native_client::{ClientError, NativeClient},
        windows_service::user_bridge::UserControlClient,
    };
    use miocube_types::desktop_stream::IssueTime;
    use tokio::{
        sync::{mpsc, watch},
        task::JoinHandle,
    };

    use super::*;

    pub(crate) enum ViewerRoute {
        Native(Arc<NativeClient>),
        Pipe {
            pipe_name: String,
            control: Arc<UserControlClient>,
        },
    }

    pub(crate) struct Controller {
        data_dir: PathBuf,
        media: Option<WindowsMedia>,
        prefs: ViewerPrefsStore,
        host_mute_tx: watch::Sender<bool>,
        running: Option<Running>,
        playback: PlaybackStatus,
        pending_display_index: Option<(String, usize)>,
        action_issue: Option<(IssueTime, StreamIssue)>,
        restore_failed: bool,
    }

    struct Running {
        peer: String,
        intent: ViewerInputIntent,
        stop: watch::Sender<bool>,
        commands: mpsc::UnboundedSender<ViewerCommand>,
        task: JoinHandle<()>,
    }

    impl Controller {
        pub(crate) fn new(data_dir: &Path, restore_local_host: bool) -> Self {
            let prefs = ViewerPrefsStore::open(data_dir.to_path_buf());
            let (host_mute_tx, _) = watch::channel(prefs.current().host_mute_enabled);
            if restore_local_host {
                // A crashed host may have left a monitor on a viewer-driven mode.
                match recover_display_modes(data_dir) {
                    Ok(0) => {}
                    Ok(restored) => {
                        eprintln!("MioCube restored {restored} host display mode(s) after a crash")
                    }
                    Err(error) => eprintln!(
                        "MioCube host display mode recovery failed: {}",
                        crate::diagnostics::sanitize_diagnostic_text(&error.to_string())
                    ),
                }
                // A crashed host may also have left its default render endpoint muted.
                match recover_host_audio_mute(data_dir) {
                    Ok(false) => {}
                    Ok(true) => {
                        eprintln!("MioCube restored host speaker mute state after a crash")
                    }
                    Err(error) => eprintln!(
                        "MioCube host audio mute recovery failed: {}",
                        crate::diagnostics::sanitize_diagnostic_text(&error.to_string())
                    ),
                }
            }
            Self {
                data_dir: data_dir.to_path_buf(),
                media: None,
                prefs,
                host_mute_tx,
                running: None,
                playback: PlaybackStatus::default(),
                pending_display_index: None,
                action_issue: None,
                restore_failed: false,
            }
        }

        pub(crate) fn seed_view(&self, view: &mut ViewState) {
            let (prefs_revision, prefs) = self.prefs.current_with_rev();
            view.prefs = prefs;
            view.prefs_revision = prefs_revision;
            view.replace_all_peer_caps(self.prefs.all_peer_caps());
        }

        pub(crate) fn record_action_result(&mut self, result: &Result<(), ClientError>) {
            self.action_issue = result.as_ref().err().map(|error| {
                let issue = stream_issue_from_error(error);
                eprintln!(
                    "MioCube desktop stream action failed: {}",
                    crate::diagnostics::sanitize_diagnostic_text(&error.to_string())
                );
                (IssueTime::now(), issue)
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
                let host_mute_rx = self.host_mute_tx.subscribe();
                let host = self
                    .media()?
                    .capture_host_with_mute(None, &data_dir, host_mute_rx)?;
                client.restore_desktop_stream_host(host).await
            }
            .await;
            if let Err(error) = result {
                let issue = stream_issue_from_error(&error);
                eprintln!(
                    "MioCube desktop stream host restore failed: {}",
                    crate::diagnostics::sanitize_diagnostic_text(&error.to_string())
                );
                self.action_issue = Some((IssueTime::now(), issue));
                self.restore_failed = true;
            }
        }

        pub(crate) async fn set_local_host_enabled(
            &mut self,
            client: &NativeClient,
            enabled: bool,
        ) -> Result<(), ClientError> {
            self.restore_failed = false;
            let host = if enabled {
                let data_dir = self.data_dir.clone();
                let host_mute = self.host_mute_tx.subscribe();
                Some(
                    self.media()?
                        .capture_host_with_mute(None, &data_dir, host_mute)?,
                )
            } else {
                None
            };
            client.set_desktop_stream_host_enabled(enabled, host).await
        }

        pub(crate) fn open(
            &mut self,
            route: ViewerRoute,
            peer: String,
            intent: ViewerInputIntent,
        ) -> Result<(), ClientError> {
            if !should_open_viewer(self.running.is_some(), intent)? {
                return Ok(());
            }
            self.pending_display_index = None;
            let member = peer.parse()?;
            let media = self.media()?.clone();
            let (stop, stop_rx) = watch::channel(false);
            let (commands, commands_rx) = mpsc::unbounded_channel();
            self.playback = PlaybackStatus::default();
            let playback = self.playback.clone();
            let prefs_store = self.prefs.for_peer(&peer);
            let task = tokio::spawn(async move {
                // Keep the deep viewer futures out of the spawned task's layout.
                let viewer: Pin<Box<dyn Future<Output = Result<(), ClientError>> + Send + '_>> =
                    match &route {
                        ViewerRoute::Native(client) => Box::pin(media.run_viewer_with_intent(
                            client,
                            member,
                            intent,
                            prefs_store,
                            stop_rx,
                            playback,
                            commands_rx,
                        )),
                        ViewerRoute::Pipe { pipe_name, control } => {
                            Box::pin(media.run_viewer_via_service_pipe_with_intent(
                                pipe_name,
                                control,
                                member,
                                intent,
                                prefs_store,
                                stop_rx,
                                playback,
                                commands_rx,
                            ))
                        }
                    };
                if let Err(error) = viewer.await {
                    eprintln!(
                        "MioCube desktop viewer stopped: {}",
                        crate::diagnostics::sanitize_diagnostic_text(&error.to_string())
                    );
                }
            });
            self.running = Some(Running {
                peer,
                intent,
                stop,
                commands,
                task,
            });
            Ok(())
        }

        pub(crate) async fn open_display(
            &mut self,
            route: ViewerRoute,
            peer: String,
            display_index: usize,
            intent: ViewerInputIntent,
        ) -> Result<(), ClientError> {
            if self.running.is_some() && !should_open_viewer(true, intent)? {
                let same_peer = self
                    .running
                    .as_ref()
                    .is_some_and(|running| running.peer == peer);
                if same_peer {
                    let playback = self.playback.snapshot();
                    if playback.displays.displays.is_empty() {
                        self.pending_display_index = Some((peer, display_index));
                    } else {
                        self.pending_display_index = None;
                        if let Some(target_id) =
                            resolve_display_id(&playback.displays.displays, display_index)
                            && (playback.displays.active_display_id != Some(target_id)
                                || self.prefs.current().display_id != Some(target_id))
                        {
                            self.persist_prefs(ViewerPrefsPatch::DisplayId(Some(target_id)))
                                .await?;
                        }
                    }
                }
                return Ok(());
            }
            self.open(route, peer.clone(), intent)?;
            self.pending_display_index = Some((peer, display_index));
            Ok(())
        }

        pub(crate) fn send_ctrl_alt_del(&self) {
            if let Some(running) = &self.running
                && running.intent == ViewerInputIntent::Interactive
            {
                let _ = running.commands.send(ViewerCommand::SendCtrlAltDel);
            }
        }

        pub(crate) fn viewer_active(&self) -> bool {
            self.running.is_some()
        }

        pub(crate) async fn persist_edit(
            &mut self,
            edit: PreferenceEdit,
        ) -> Result<(), ClientError> {
            let saved = edit.save(&self.prefs).await?;
            self.host_mute_tx.send_replace(saved.host_mute_enabled);
            Ok(())
        }

        pub(crate) async fn persist_prefs(
            &mut self,
            patch: ViewerPrefsPatch,
        ) -> Result<(), ClientError> {
            let (_, saved) = self.prefs.apply_patch_async(patch).await?;
            self.host_mute_tx.send_replace(saved.host_mute_enabled);
            Ok(())
        }

        pub(crate) async fn persist_peer_caps(
            &mut self,
            peer: &str,
            patch: miocube_types::desktop_stream::PeerStreamCapsPatch,
        ) -> Result<miocube_types::desktop_stream::PeerStreamCaps, ClientError> {
            let (_, updated) = self.prefs.apply_peer_caps_patch_async(peer, patch).await?;
            Ok(updated)
        }

        #[allow(dead_code)]
        pub(crate) fn save_prefs(&mut self, patch: ViewerPrefsPatch) -> Result<(), ClientError> {
            let (_, saved) = self.prefs.apply_patch(patch)?;
            // Preserve the saved value even before capture subscribes.
            self.host_mute_tx.send_replace(saved.host_mute_enabled);
            Ok(())
        }

        pub(crate) fn local_host_mute_enabled(&self) -> bool {
            self.prefs.current().host_mute_enabled
        }

        pub(crate) async fn reap(&mut self) {
            if self
                .running
                .as_ref()
                .is_some_and(|running| running.task.is_finished())
            {
                self.close().await;
            }
        }

        pub(crate) fn request_close(&self) {
            if let Some(running) = &self.running {
                running.stop.send_replace(true);
            }
        }

        pub(crate) async fn close(&mut self) {
            self.pending_display_index = None;
            if let Some(running) = self.running.take() {
                running.stop.send_replace(true);
                if let Err(error) = running.task.await {
                    eprintln!(
                        "MioCube desktop viewer task failed: {}",
                        crate::diagnostics::sanitize_diagnostic_text(&error.to_string())
                    );
                    self.action_issue = Some((IssueTime::now(), StreamIssue::Window));
                }
            }
        }

        async fn apply_pending_display_switch(&mut self, playback: &ViewerStatus) {
            let viewing = self.running.as_ref().map(|running| running.peer.as_str());
            let Some(target_id) = take_pending_display_switch(
                &mut self.pending_display_index,
                viewing,
                &playback.displays,
            ) else {
                return;
            };
            if let Err(error) = self
                .persist_prefs(ViewerPrefsPatch::DisplayId(Some(target_id)))
                .await
            {
                eprintln!(
                    "MioCube desktop viewer display switch failed: {}",
                    crate::diagnostics::sanitize_diagnostic_text(&error.to_string())
                );
            }
        }

        pub(crate) async fn refresh_playback(&mut self, view: &mut ViewState) {
            self.reap().await;
            let playback = self.playback.snapshot();
            self.apply_pending_display_switch(&playback).await;
            view.viewing = self.running.as_ref().map(|running| running.peer.clone());
            view.playback = playback;
            let (revision, mut prefs) = self.prefs.current_with_rev();
            prefs.host_mute_enabled = view.prefs.host_mute_enabled;
            view.prefs_revision = revision;
            view.prefs = prefs;
            view.replace_all_peer_caps(self.prefs.all_peer_caps());
            if let Some(issue) = view.playback.last_issue {
                view.issue(Some(issue));
            }
        }

        pub(crate) async fn snapshot(
            &mut self,
            host: Option<miocube_types::host_ipc::DesktopStreamHostStatusDto>,
            host_issue_at: Option<IssueTime>,
            prev: &ViewState,
        ) -> ViewState {
            self.reap().await;
            let playback = self.playback.snapshot();
            self.apply_pending_display_switch(&playback).await;
            let (prefs_revision, prefs) = self.prefs.current_with_rev();
            let mut view = ViewState {
                viewing: self.running.as_ref().map(|running| running.peer.clone()),
                open_requests: prev.open_requests,
                prefs,
                peer_caps: self.prefs.all_peer_caps(),
                prefs_revision,
                host_mute_revision: prev.host_mute_revision,
                error: prev.error.clone(),
                playback,
                ..ViewState::default()
            };
            let host_issue = host.as_ref().and_then(|host| host.last_issue);
            if let Some(host) = host {
                view.apply_host_status(host);
            }
            let latest = [
                self.action_issue,
                view.playback.last_issue_at.zip(view.playback.last_issue),
                host_issue_at.zip(host_issue),
            ]
            .into_iter()
            .flatten()
            .max_by_key(|(at, _)| *at)
            .map(|(_, issue)| issue)
            .or(host_issue);
            view.issue(latest);
            view
        }
    }
}

#[cfg(all(windows, feature = "host-runtime"))]
pub(crate) use windows::{Controller, ViewerRoute};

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
        Route, diagnostics,
        node::{Snapshot, Stage, Worker},
        ui_refresh_tests::{find_press_node, with_local_member},
    };

    use super::*;

    #[test]
    fn completing_an_open_without_a_viewer_invalidates_only_that_attempt() {
        let mut view = ViewState::default();
        let aborted = view.open_requests;
        view.complete_open_request();
        assert_ne!(view.open_requests, aborted);
        assert!(!view.open());

        let retried = view.open_requests;
        view.complete_open_request();
        assert_ne!(view.open_requests, retried);
        assert!(!view.open());
    }

    const PEER: &str = "0123456789ab789";

    static ACTIONS: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<crate::node::Submission>>> =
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
        let ui = Ui::new(
            WORKER.get_or_init(|| {
                let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
                *ACTIONS.lock().unwrap() = Some(receiver);
                Worker {
                    sender,
                    state: Arc::new(Mutex::new(Snapshot::default())),
                    #[cfg(all(windows, feature = "host-runtime"))]
                    active_client: Default::default(),
                }
            }),
            with_local_member(initial),
        );
        ui.developer_debug.set(true);
        ui.navigate(Route::Stream);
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
                    stream.complete_open_request();
                    stream.viewing = Some(state.devices[0].id.clone());
                    stream.viewer = Some(state.devices[0].id.clone());
                    stream.encoder = Some(Codec::Av1);
                    stream.encoder_label = Some(EncoderLabel::new("av1_nvenc"));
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
                        ..Default::default()
                    };
                    stream.prefs_revision += 1;
                    stream.playback = ViewerStatus {
                        phase: ViewerPhase::Live,
                        codec: Some(Codec::Hevc),
                        encoder: Some(Codec::Hevc),
                        encoder_name: Some("custom-hevc".into()),
                        decoder_name: Some("hevc/d3d11va".into()),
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
        core.set_content_culling(false);
        core.mount_root(&Root::of::<StreamDuringRefresh>());
        let initial = core.commit().unwrap();
        let [back_btn, diag_btn] = ["← 返回全部设备", "打开自诊断"]
            .map(|label| find_press_node(&initial.items, label));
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
        .map(|label| find_press_node(&initial.items, label));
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
            MountItem::Delete { id } | MountItem::Remove { id } if [master, peer, hevc, allow, open, diag_btn].contains(id))));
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

        {
            let mut actions = ACTIONS.lock().unwrap();
            let actions = actions.as_mut().unwrap();
            assert!(matches!(
                actions.try_recv().unwrap().action,
                node::Action::DesktopStream(Action::HostEnabled(true))
            ));
            assert!(matches!(
                actions.try_recv().unwrap().action,
                node::Action::DesktopStream(Action::Access(peer, true)) if peer == PEER
            ));
            for expected in [
                ViewerPrefsPatch::Codec(Codec::Hevc),
                ViewerPrefsPatch::ResolutionCap(EncodeResolutionCap::P1440),
                ViewerPrefsPatch::TargetFps(TargetFps::Fps120),
                ViewerPrefsPatch::MaxBitrate(MaxBitrate::Mbps30),
                ViewerPrefsPatch::Vsync(false),
                ViewerPrefsPatch::HideFloatingButton(true),
                ViewerPrefsPatch::ImmersiveKeys(true),
                ViewerPrefsPatch::ConstantFps(true),
            ] {
                let node::Action::DesktopStream(Action::EditPrefs(edit)) =
                    actions.try_recv().unwrap().action
                else {
                    panic!("expected viewer edit");
                };
                assert_eq!(edit.patch, expected);
                let _ = edit.done.send((edit.id, None));
            }
            assert!(matches!(
                actions.try_recv().unwrap().action,
                node::Action::DesktopStream(Action::Open(peer)) if peer == PEER
            ));
            let node::Action::DesktopStream(Action::EditPrefs(edit)) =
                actions.try_recv().unwrap().action
            else {
                panic!("expected codec edit");
            };
            assert_eq!(edit.patch, ViewerPrefsPatch::Codec(Codec::H264));
            let _ = edit.done.send((edit.id, None));
        }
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
            "匹配本机 · 已选",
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
        for node in [master, hevc, allow, open] {
            assert!(core.component_event(node, EventKind::Press, &EventPayload::None));
        }
        let _ = core.commit();
        assert!(core.component_event(back_btn, EventKind::Press, &EventPayload::None));
        let home_again = core.commit().expect("returned to daily lens");
        let clipboard = find_press_node(&home_again.items, "通用剪贴板");
        assert!(core.component_event(clipboard, EventKind::Press, &EventPayload::None));
        core.commit();
        assert!(core.component_event(diag_btn, EventKind::Press, &EventPayload::None));
        let diag = core.commit().expect("self-diagnostics opened");
        let expand = find_press_node(&diag.items, "技术参数");
        assert!(core.component_event(expand, EventKind::Press, &EventPayload::None));
        let details = core.commit().expect("diagnostics details expanded");
        let copy = find_press_node(&details.items, "复制脱敏摘要");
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
                        && text.contains("编码 custom-hevc")
                }))
        );
        let mut actions = ACTIONS.lock().unwrap();
        let actions = actions.as_mut().unwrap();
        assert!(matches!(
            actions.try_recv().unwrap().action,
            node::Action::DesktopStream(Action::HostEnabled(false))
        ));
        assert!(matches!(
            actions.try_recv().unwrap().action,
            node::Action::DesktopStream(Action::EditPrefs(edit)) if edit.patch == ViewerPrefsPatch::Codec(Codec::Hevc)
        ));
        assert!(matches!(
            actions.try_recv().unwrap().action,
            node::Action::DesktopStream(Action::Access(peer, false)) if peer == PEER
        ));
        assert!(matches!(
            actions.try_recv().unwrap().action,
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
            ..Default::default()
        };
        let ui = Ui::new(
            WORKER.get_or_init(|| {
                let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
                Worker {
                    sender,
                    state: Arc::new(Mutex::new(Snapshot::default())),
                    #[cfg(all(windows, feature = "host-runtime"))]
                    active_client: Default::default(),
                }
            }),
            with_local_member(initial),
        );
        ui.navigate(Route::Stream);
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

    #[test]
    fn host_mute_watch_send_replace_reaches_late_subscriber_after_initial_receiver_drops() {
        let (tx, initial_rx) = tokio::sync::watch::channel(true);
        drop(initial_rx);
        // Toggle OFF while zero receivers exist (before host streaming starts).
        tx.send_replace(false);
        let late_rx = tx.subscribe();
        assert!(
            !*late_rx.borrow(),
            "late host subscriber must observe toggle-before-subscribe value"
        );
    }

    #[test]
    fn pending_display_switch_resolves_spatial_order_and_clears_without_looping() {
        let right_primary = DisplayDescriptor {
            id: 1,
            name: "显示器 1".into(),
            width: 2560,
            height: 1440,
            refresh_hz: 144,
            origin_x: 0,
            origin_y: 0,
            primary: true,
            device_name: r"\\.\DISPLAY1".into(),
        };
        let left_secondary = DisplayDescriptor {
            id: 2,
            name: "显示器 2".into(),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            origin_x: -1920,
            origin_y: 0,
            primary: false,
            device_name: r"\\.\DISPLAY2".into(),
        };
        let topology = DisplayTopology {
            displays: vec![right_primary, left_secondary],
            active_display_id: Some(1),
            mode_notice: None,
        };

        // Spatial order puts left_secondary (origin_x = -1920) at index 0, right_primary at index 1.
        assert_eq!(resolve_display_id(&topology.displays, 0), Some(2));
        assert_eq!(resolve_display_id(&topology.displays, 1), Some(1));
        assert_eq!(resolve_display_id(&topology.displays, 2), None);

        // Waiting while topology is empty keeps pending intact.
        let mut pending = Some((PEER.to_owned(), 0));
        assert_eq!(
            take_pending_display_switch(&mut pending, Some(PEER), &DisplayTopology::default()),
            None
        );
        assert_eq!(pending, Some((PEER.to_owned(), 0)));

        // Once displays arrive, resolves index 0 -> display id 2 and clears pending.
        assert_eq!(
            take_pending_display_switch(&mut pending, Some(PEER), &topology),
            Some(2)
        );
        assert_eq!(pending, None);
        assert_eq!(
            take_pending_display_switch(&mut pending, Some(PEER), &topology),
            None
        );

        // Already on target display -> clears pending without redundant switch.
        let mut pending = Some((PEER.to_owned(), 1));
        assert_eq!(
            take_pending_display_switch(&mut pending, Some(PEER), &topology),
            None
        );
        assert_eq!(pending, None);

        // Out-of-bounds index -> clears pending without looping.
        let mut pending = Some((PEER.to_owned(), 5));
        assert_eq!(
            take_pending_display_switch(&mut pending, Some(PEER), &topology),
            None
        );
        assert_eq!(pending, None);

        // Peer mismatch or closed session -> clears stale pending switch.
        let mut pending = Some((PEER.to_owned(), 0));
        assert_eq!(
            take_pending_display_switch(&mut pending, Some("other-peer"), &topology),
            None
        );
        assert_eq!(pending, None);

        let mut pending = Some((PEER.to_owned(), 0));
        assert_eq!(take_pending_display_switch(&mut pending, None, &topology), None);
        assert_eq!(pending, None);
    }
}

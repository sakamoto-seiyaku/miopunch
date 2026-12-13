//! Cross-platform geometry, VSync present-mode rules, Parsec overlay state
//! machine, layout, hit-testing, and telemetry formatting for the desktop
//! stream viewer.

use crate::path_selection::MemberPathKind;

use super::{
    AudioHostState, Codec, CtrlAltDelOutcome, DisplayDescriptor, EncodeResolutionCap,
    HostDisplayMode, MaxBitrate, StreamIssue, TargetFps, ViewerPhase, ViewerPrefs,
    ViewerPrefsPatch, ViewerStatus, display_routing::short_display_label,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PixelRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl PixelRect {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn width(self) -> i32 {
        self.right - self.left
    }

    pub const fn height(self) -> i32 {
        self.bottom - self.top
    }

    pub const fn contains(self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
}

/// Computes the visible source sub-rectangle inside a coded hardware texture,
/// cropping codec alignment padding (for example AV1 `1920x1088` -> `1920x1080`).
pub fn source_crop_rect(coded_w: u32, coded_h: u32, visible_w: u32, visible_h: u32) -> PixelRect {
    let right = if visible_w > 0 && visible_w <= coded_w {
        visible_w
    } else {
        coded_w
    };
    let bottom = if visible_h > 0 && visible_h <= coded_h {
        visible_h
    } else {
        coded_h
    };
    PixelRect::new(0, 0, right as i32, bottom as i32)
}

/// Computes the aspect-preserving letterbox destination rectangle inside the
/// pure D3D11 video client area `(0, 0, client_w, client_h)`.
///
/// Matches the exact integer arithmetic in C `compute_letterbox_rect` so video
/// presentation and pointer coordinate normalization stay pixel-aligned.
pub fn letterbox_rect(client_w: u32, client_h: u32, visible_w: u32, visible_h: u32) -> PixelRect {
    if client_w == 0 || client_h == 0 || visible_w == 0 || visible_h == 0 {
        return PixelRect::new(0, 0, client_w as i32, client_h as i32);
    }
    let (out_w, out_h) = if u64::from(client_w) * u64::from(visible_h)
        >= u64::from(client_h) * u64::from(visible_w)
    {
        let out_h = client_h;
        let out_w = ((u64::from(client_h) * u64::from(visible_w)) / u64::from(visible_h))
            .clamp(1, u64::from(client_w)) as u32;
        (out_w, out_h)
    } else {
        let out_w = client_w;
        let out_h = ((u64::from(client_w) * u64::from(visible_h)) / u64::from(visible_w))
            .clamp(1, u64::from(client_h)) as u32;
        (out_w, out_h)
    };
    let left = ((client_w - out_w) / 2) as i32;
    let top = ((client_h - out_h) / 2) as i32;
    PixelRect::new(left, top, left + out_w as i32, top + out_h as i32)
}

/// Maps a client-area pointer pixel onto the `[0, 65535]` remote coordinate
/// space inside `video_rect`, clamping onto the letterboxed video image.
pub fn normalize_video_point(x: i32, y: i32, video_rect: PixelRect) -> Option<(u16, u16)> {
    let width = video_rect.width();
    let height = video_rect.height();
    if width <= 0 || height <= 0 {
        return None;
    }
    let rx = (x - video_rect.left).clamp(0, width - 1);
    let ry = (y - video_rect.top).clamp(0, height - 1);
    let nx = if width <= 1 {
        0
    } else {
        ((i64::from(rx) * 65535 + i64::from(width - 1) / 2) / i64::from(width - 1)) as u16
    };
    let ny = if height <= 1 {
        0
    } else {
        ((i64::from(ry) * 65535 + i64::from(height - 1) / 2) / i64::from(height - 1)) as u16
    };
    Some((nx, ny))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PresentParams {
    pub sync_interval: u32,
    pub allow_tearing_flag: bool,
}

/// Computes `IDXGISwapChain1::Present(sync_interval, flags)` parameters.
pub fn present_params(vsync: bool, tearing_supported: bool) -> PresentParams {
    if vsync {
        PresentParams {
            sync_interval: 1,
            allow_tearing_flag: false,
        }
    } else {
        PresentParams {
            sync_interval: 0,
            allow_tearing_flag: tearing_supported,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverlayDisplay {
    /// Popup window is hidden (`SW_HIDE`) so borderless fullscreen (`F11`)
    /// runs unobstructed in DWM Independent Flip mode.
    Hidden,
    /// Only the compact top-left floating pill button is displayed.
    FloatingPill,
    /// Full expandable Parsec-style semi-transparent control bar is displayed.
    ExpandedBar,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OverlayState {
    pub expanded: bool,
    pub fullscreen: bool,
    pub hide_floating_button: bool,
    pub minimized: bool,
    pub owner_visible: bool,
}

impl OverlayState {
    pub fn new(hide_floating_button: bool) -> Self {
        Self {
            expanded: false,
            fullscreen: false,
            hide_floating_button,
            minimized: false,
            owner_visible: true,
        }
    }

    pub fn display(&self) -> OverlayDisplay {
        if !self.owner_visible || self.minimized {
            OverlayDisplay::Hidden
        } else if self.expanded {
            OverlayDisplay::ExpandedBar
        } else if self.hide_floating_button {
            OverlayDisplay::Hidden
        } else {
            OverlayDisplay::FloatingPill
        }
    }

    pub fn toggle_expanded(&mut self) {
        self.expanded = !self.expanded;
    }

    pub fn set_expanded(&mut self, expanded: bool) {
        self.expanded = expanded;
    }

    pub fn set_fullscreen(&mut self, fullscreen: bool) {
        self.fullscreen = fullscreen;
        if fullscreen {
            self.expanded = false;
        }
    }

    pub fn set_hide_floating_button(&mut self, hide: bool) {
        self.hide_floating_button = hide;
    }

    pub fn set_owner_visibility(&mut self, visible: bool, minimized: bool) {
        self.owner_visible = visible;
        self.minimized = minimized;
    }

    /// True when the viewer is in borderless fullscreen with no overlay popup
    /// shown over the swap chain, enabling DWM Independent Flip.
    pub fn is_independent_flip_ready(&self) -> bool {
        self.fullscreen && self.display() == OverlayDisplay::Hidden
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverlayHit {
    ToggleBar,
    Codec(Codec),
    ResolutionCap(EncodeResolutionCap),
    TargetFps(TargetFps),
    MaxBitrate(MaxBitrate),
    HostDisplayMode(HostDisplayMode),
    /// Switch the captured host display (`DisplayDescriptor::id`).
    Display(u32),
    ToggleVsync,
    ToggleHideFloatingButton,
    /// Optional immersive system-key passthrough (`沉浸热键`).
    ToggleImmersiveKeys,
    /// Parsec-style constant FPS (`恒定帧率`), hot-applied via `UpdateSettings`.
    ToggleConstantFps,
    /// Viewer system audio toggle (`声音：开` / `声音：关`), hot-applied without reconnecting.
    ToggleAudio,
    /// Viewer local software playback volume step (`25` / `50` / `75` / `100`).
    AudioVolume(u8),
    /// Send Windows Secure Attention Sequence (`Ctrl+Alt+Del`) to the host.
    SendCtrlAltDel,
    ToggleFullscreen,
    Disconnect,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverlayAction {
    ToggleBar,
    UpdatePrefs(ViewerPrefs),
    SelectDisplay(u32),
    SendCtrlAltDel,
    ToggleFullscreen,
    Disconnect,
}

/// Shared label of the immersive system-key toggle (overlay and NSH panel).
pub fn immersive_keys_label(enabled: bool) -> &'static str {
    if enabled {
        "沉浸热键 · 已开启"
    } else {
        "沉浸热键 · 已关闭"
    }
}

/// Shared label of the constant-FPS toggle (overlay and NSH panel).
pub fn constant_fps_label(enabled: bool) -> &'static str {
    if enabled {
        "恒定帧率 · 已开启"
    } else {
        "恒定帧率 · 已关闭"
    }
}

/// Shared label of the host auto-mute toggle (NSH host panel).
pub fn host_mute_label(enabled: bool) -> &'static str {
    if enabled {
        "被观看时自动静音本机扬声器 · 已开启"
    } else {
        "被观看时自动静音本机扬声器 · 已关闭"
    }
}

/// Shared label of the viewer sound toggle (overlay and NSH viewer panel).
pub fn viewer_sound_label(enabled: bool) -> &'static str {
    if enabled {
        "声音：开"
    } else {
        "声音：关"
    }
}

/// Shared label of a viewer playback volume step.
pub fn audio_volume_label(percent: u8) -> &'static str {
    match percent {
        25 => "25%",
        50 => "50%",
        75 => "75%",
        _ => "100%",
    }
}

/// Formats the host audio capture & auto-mute status line for panel & diagnostics.
pub fn format_host_audio_status(
    state: Option<AudioHostState>,
    host_muted: bool,
) -> Option<&'static str> {
    match state? {
        AudioHostState::AndroidPlaybackCapture => Some("音频：Android 播放捕获"),
        AudioHostState::LinuxPipeWire => Some("音频：PipeWire"),
        AudioHostState::ProcessLoopback if host_muted => Some("音频：系统采音（已静音本机）"),
        AudioHostState::ProcessLoopback => Some("音频：系统采音（本机未静音）"),
        AudioHostState::EndpointLoopbackNoMute => Some("音频：兼容回环（不静音本机）"),
        AudioHostState::DisabledByViewer if host_muted => Some("音频：观看端已静音（已静音本机）"),
        AudioHostState::DisabledByViewer => Some("音频：观看端已静音"),
        AudioHostState::Unavailable => Some("音频：无输出设备（仅画面）"),
    }
}

/// Converts a preference-mutating overlay click into a field-level patch so
/// concurrent edits from the NSH panel are not clobbered by a stale snapshot.
pub fn overlay_hit_patch(prefs: ViewerPrefs, hit: OverlayHit) -> Option<ViewerPrefsPatch> {
    match hit {
        OverlayHit::Codec(codec) => Some(ViewerPrefsPatch::Codec(codec)),
        OverlayHit::ResolutionCap(cap) => Some(ViewerPrefsPatch::ResolutionCap(cap)),
        OverlayHit::TargetFps(fps) => Some(ViewerPrefsPatch::TargetFps(fps)),
        OverlayHit::MaxBitrate(bitrate) => Some(ViewerPrefsPatch::MaxBitrate(bitrate)),
        OverlayHit::HostDisplayMode(mode) => Some(ViewerPrefsPatch::HostDisplayMode(mode)),
        OverlayHit::ToggleVsync => Some(ViewerPrefsPatch::Vsync(!prefs.vsync)),
        OverlayHit::ToggleHideFloatingButton => Some(ViewerPrefsPatch::HideFloatingButton(
            !prefs.hide_floating_button,
        )),
        OverlayHit::ToggleImmersiveKeys => {
            Some(ViewerPrefsPatch::ImmersiveKeys(!prefs.immersive_keys))
        }
        OverlayHit::ToggleConstantFps => Some(ViewerPrefsPatch::ConstantFps(!prefs.constant_fps)),
        OverlayHit::ToggleAudio => Some(ViewerPrefsPatch::AudioEnabled(!prefs.audio_enabled)),
        OverlayHit::AudioVolume(percent) => Some(ViewerPrefsPatch::AudioVolumePercent(percent)),
        OverlayHit::ToggleBar
        | OverlayHit::Display(_)
        | OverlayHit::SendCtrlAltDel
        | OverlayHit::ToggleFullscreen
        | OverlayHit::Disconnect => None,
    }
}

pub fn apply_overlay_hit(mut prefs: ViewerPrefs, hit: OverlayHit) -> OverlayAction {
    match hit {
        OverlayHit::ToggleBar => OverlayAction::ToggleBar,
        OverlayHit::Codec(codec) => {
            prefs.codec = codec;
            OverlayAction::UpdatePrefs(prefs)
        }
        OverlayHit::ResolutionCap(cap) => {
            prefs.resolution_cap = cap;
            OverlayAction::UpdatePrefs(prefs)
        }
        OverlayHit::TargetFps(fps) => {
            prefs.target_fps = fps;
            OverlayAction::UpdatePrefs(prefs)
        }
        OverlayHit::MaxBitrate(bitrate) => {
            prefs.max_bitrate = bitrate;
            OverlayAction::UpdatePrefs(prefs)
        }
        OverlayHit::HostDisplayMode(mode) => {
            prefs.host_display_mode = mode;
            OverlayAction::UpdatePrefs(prefs)
        }
        OverlayHit::Display(id) => OverlayAction::SelectDisplay(id),
        OverlayHit::ToggleVsync => {
            prefs.vsync = !prefs.vsync;
            OverlayAction::UpdatePrefs(prefs)
        }
        OverlayHit::ToggleHideFloatingButton => {
            prefs.hide_floating_button = !prefs.hide_floating_button;
            OverlayAction::UpdatePrefs(prefs)
        }
        OverlayHit::ToggleImmersiveKeys => {
            prefs.immersive_keys = !prefs.immersive_keys;
            OverlayAction::UpdatePrefs(prefs)
        }
        OverlayHit::ToggleConstantFps => {
            prefs.constant_fps = !prefs.constant_fps;
            OverlayAction::UpdatePrefs(prefs)
        }
        OverlayHit::ToggleAudio => {
            ViewerPrefsPatch::AudioEnabled(!prefs.audio_enabled).apply(&mut prefs);
            OverlayAction::UpdatePrefs(prefs)
        }
        OverlayHit::AudioVolume(percent) => {
            ViewerPrefsPatch::AudioVolumePercent(percent).apply(&mut prefs);
            OverlayAction::UpdatePrefs(prefs)
        }
        OverlayHit::SendCtrlAltDel => OverlayAction::SendCtrlAltDel,
        OverlayHit::ToggleFullscreen => OverlayAction::ToggleFullscreen,
        OverlayHit::Disconnect => OverlayAction::Disconnect,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ButtonTone {
    Normal,
    Selected,
    Danger,
    Pill,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OverlayButton {
    pub hit: OverlayHit,
    pub rect: PixelRect,
    pub label: String,
    pub tone: ButtonTone,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OverlayLabel {
    pub rect: PixelRect,
    pub text: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OverlayLayout {
    pub display: OverlayDisplay,
    pub offset_x: i32,
    pub offset_y: i32,
    pub width: i32,
    pub height: i32,
    pub buttons: Vec<OverlayButton>,
    pub labels: Vec<OverlayLabel>,
    pub telemetry_rect: Option<PixelRect>,
    pub telemetry_text: String,
}

impl OverlayLayout {
    pub fn build(
        display: OverlayDisplay,
        client_w: i32,
        client_h: i32,
        dpi: u32,
        prefs: ViewerPrefs,
        fullscreen: bool,
        telemetry_text: String,
        displays: &[DisplayDescriptor],
        active_display_id: Option<u32>,
    ) -> Option<Self> {
        if display == OverlayDisplay::Hidden || client_w <= 0 || client_h <= 0 {
            return None;
        }
        let scale = |logical: i32| -> i32 {
            let dpi = dpi.max(96) as i64;
            ((i64::from(logical) * dpi + 48) / 96).max(1) as i32
        };
        let margin = scale(12);
        let max_w = (client_w - margin * 2).max(scale(140));

        match display {
            OverlayDisplay::Hidden => None,
            OverlayDisplay::FloatingPill => {
                let width = scale(112).min(max_w);
                let height = scale(34).min(client_h.max(1));
                Some(Self {
                    display,
                    offset_x: margin,
                    offset_y: margin,
                    width,
                    height,
                    buttons: vec![OverlayButton {
                        hit: OverlayHit::ToggleBar,
                        rect: PixelRect::new(0, 0, width, height),
                        label: "Mio · 控制".into(),
                        tone: ButtonTone::Pill,
                    }],
                    labels: Vec::new(),
                    telemetry_rect: None,
                    telemetry_text,
                })
            }
            OverlayDisplay::ExpandedBar => {
                let max_panel_h = (client_h - margin * 2).max(1);
                let build_expanded = |panel_w: i32,
                                      pad_x: i32,
                                      pad_y: i32,
                                      row_h: i32,
                                      row_gap: i32,
                                      chip_gap: i32,
                                      group_gap: i32,
                                      compact: bool| {
                    let right_limit = panel_w - pad_x;

                    let mut buttons = Vec::new();
                    let mut labels = Vec::new();

                    // Row 0: Collapse pill + compact live telemetry
                    let row0_y = pad_y;
                    let pill_w = scale(82).min((panel_w - pad_x * 2).max(1));
                    buttons.push(OverlayButton {
                        hit: OverlayHit::ToggleBar,
                        rect: PixelRect::new(pad_x, row0_y, pad_x + pill_w, row0_y + row_h),
                        label: "Mio · 收起".into(),
                        tone: ButtonTone::Pill,
                    });
                    let telemetry_left = pad_x + pill_w + scale(10);
                    let telemetry_rect = (right_limit > telemetry_left + scale(40)).then_some(
                        PixelRect::new(telemetry_left, row0_y, right_limit, row0_y + row_h),
                    );

                    // Flowing button rows for settings and actions
                    let mut cursor_x = pad_x;
                    let mut cursor_y = row0_y + row_h + row_gap;

                    let advance_line = |cx: &mut i32, cy: &mut i32| {
                        *cx = pad_x;
                        *cy += row_h + row_gap;
                    };

                    let mut place_group =
                        |new_line: bool,
                         title: &str,
                         title_logical_w: i32,
                         items: &[(OverlayHit, &str, i32, ButtonTone)]| {
                            if new_line && !compact && cursor_x > pad_x {
                                advance_line(&mut cursor_x, &mut cursor_y);
                            }
                            let label_w = scale(title_logical_w);
                            let first_btn_w = items.first().map(|item| scale(item.2)).unwrap_or(0);
                            if cursor_x > pad_x
                                && cursor_x + label_w + chip_gap + first_btn_w > right_limit
                            {
                                advance_line(&mut cursor_x, &mut cursor_y);
                            }
                            labels.push(OverlayLabel {
                                rect: PixelRect::new(
                                    cursor_x,
                                    cursor_y,
                                    (cursor_x + label_w).min(right_limit),
                                    cursor_y + row_h,
                                ),
                                text: title.to_owned(),
                            });
                            cursor_x += label_w + chip_gap;
                            for &(hit, label, logical_w, tone) in items {
                                let btn_w = scale(logical_w)
                                    .min((right_limit - pad_x).max(1))
                                    .max(scale(28));
                                if cursor_x > pad_x && cursor_x + btn_w > right_limit {
                                    advance_line(&mut cursor_x, &mut cursor_y);
                                }
                                buttons.push(OverlayButton {
                                    hit,
                                    rect: PixelRect::new(
                                        cursor_x,
                                        cursor_y,
                                        (cursor_x + btn_w).min(right_limit),
                                        cursor_y + row_h,
                                    ),
                                    label: label.to_owned(),
                                    tone,
                                });
                                cursor_x += btn_w + chip_gap;
                            }
                            cursor_x += group_gap - chip_gap;
                        };

                    let tone_if = |selected: bool| {
                        if selected {
                            ButtonTone::Selected
                        } else {
                            ButtonTone::Normal
                        }
                    };

                    place_group(
                        false,
                        "编码",
                        34,
                        &[
                            (
                                OverlayHit::Codec(Codec::Av1),
                                "AV1",
                                46,
                                tone_if(prefs.codec == Codec::Av1),
                            ),
                            (
                                OverlayHit::Codec(Codec::Hevc),
                                "HEVC",
                                52,
                                tone_if(prefs.codec == Codec::Hevc),
                            ),
                            (
                                OverlayHit::Codec(Codec::H264),
                                "H.264",
                                56,
                                tone_if(prefs.codec == Codec::H264),
                            ),
                        ],
                    );
                    place_group(
                        false,
                        "分辨率上限",
                        70,
                        &[
                            (
                                OverlayHit::ResolutionCap(EncodeResolutionCap::Original),
                                "原画",
                                48,
                                tone_if(prefs.resolution_cap == EncodeResolutionCap::Original),
                            ),
                            (
                                OverlayHit::ResolutionCap(EncodeResolutionCap::P1440),
                                "1440p",
                                54,
                                tone_if(prefs.resolution_cap == EncodeResolutionCap::P1440),
                            ),
                            (
                                OverlayHit::ResolutionCap(EncodeResolutionCap::P1080),
                                "1080p",
                                54,
                                tone_if(prefs.resolution_cap == EncodeResolutionCap::P1080),
                            ),
                            (
                                OverlayHit::ResolutionCap(EncodeResolutionCap::P720),
                                "720p",
                                48,
                                tone_if(prefs.resolution_cap == EncodeResolutionCap::P720),
                            ),
                        ],
                    );
                    place_group(
                        false,
                        "帧率",
                        34,
                        &[
                            (
                                OverlayHit::TargetFps(TargetFps::Fps30),
                                "30",
                                36,
                                tone_if(prefs.target_fps == TargetFps::Fps30),
                            ),
                            (
                                OverlayHit::TargetFps(TargetFps::Fps60),
                                "60",
                                36,
                                tone_if(prefs.target_fps == TargetFps::Fps60),
                            ),
                            (
                                OverlayHit::TargetFps(TargetFps::Fps120),
                                "120",
                                42,
                                tone_if(prefs.target_fps == TargetFps::Fps120),
                            ),
                        ],
                    );

                    // Force bitrate & display controls onto a fresh tidy row
                    place_group(
                        true,
                        "码率",
                        34,
                        &[
                            (
                                OverlayHit::MaxBitrate(MaxBitrate::Auto),
                                "自动",
                                44,
                                tone_if(prefs.max_bitrate == MaxBitrate::Auto),
                            ),
                            (
                                OverlayHit::MaxBitrate(MaxBitrate::Mbps3),
                                "3M",
                                36,
                                tone_if(prefs.max_bitrate == MaxBitrate::Mbps3),
                            ),
                            (
                                OverlayHit::MaxBitrate(MaxBitrate::Mbps5),
                                "5M",
                                36,
                                tone_if(prefs.max_bitrate == MaxBitrate::Mbps5),
                            ),
                            (
                                OverlayHit::MaxBitrate(MaxBitrate::Mbps10),
                                "10M",
                                42,
                                tone_if(prefs.max_bitrate == MaxBitrate::Mbps10),
                            ),
                            (
                                OverlayHit::MaxBitrate(MaxBitrate::Mbps20),
                                "20M",
                                42,
                                tone_if(prefs.max_bitrate == MaxBitrate::Mbps20),
                            ),
                            (
                                OverlayHit::MaxBitrate(MaxBitrate::Mbps30),
                                "30M",
                                42,
                                tone_if(prefs.max_bitrate == MaxBitrate::Mbps30),
                            ),
                            (
                                OverlayHit::MaxBitrate(MaxBitrate::Mbps50),
                                "50M",
                                42,
                                tone_if(prefs.max_bitrate == MaxBitrate::Mbps50),
                            ),
                        ],
                    );
                    place_group(
                        true,
                        "主机分辨率",
                        70,
                        &[
                            (
                                OverlayHit::HostDisplayMode(HostDisplayMode::KeepHost),
                                HostDisplayMode::KeepHost.label(),
                                72,
                                tone_if(prefs.host_display_mode == HostDisplayMode::KeepHost),
                            ),
                            (
                                OverlayHit::HostDisplayMode(HostDisplayMode::UseClient),
                                HostDisplayMode::UseClient.label(),
                                88,
                                tone_if(prefs.host_display_mode == HostDisplayMode::UseClient),
                            ),
                        ],
                    );
                    if !displays.is_empty() {
                        let display_labels: Vec<String> =
                            displays.iter().map(short_display_label).collect();
                        let display_items: Vec<(OverlayHit, &str, i32, ButtonTone)> = displays
                            .iter()
                            .zip(&display_labels)
                            .map(|(display, label)| {
                                (
                                    OverlayHit::Display(display.id),
                                    label.as_str(),
                                    112,
                                    tone_if(active_display_id == Some(display.id)),
                                )
                            })
                            .collect();
                        place_group(true, "显示器 (Ctrl+Shift+D)", 124, &display_items);
                    }
                    let sound_label = viewer_sound_label(prefs.audio_enabled);
                    place_group(
                        true,
                        "音频",
                        34,
                        &[
                            (
                                OverlayHit::ToggleAudio,
                                sound_label,
                                68,
                                tone_if(prefs.audio_enabled),
                            ),
                            (
                                OverlayHit::AudioVolume(25),
                                "25%",
                                42,
                                tone_if(prefs.audio_volume_percent == 25),
                            ),
                            (
                                OverlayHit::AudioVolume(50),
                                "50%",
                                42,
                                tone_if(prefs.audio_volume_percent == 50),
                            ),
                            (
                                OverlayHit::AudioVolume(75),
                                "75%",
                                42,
                                tone_if(prefs.audio_volume_percent == 75),
                            ),
                            (
                                OverlayHit::AudioVolume(100),
                                "100%",
                                48,
                                tone_if(prefs.audio_volume_percent == 100),
                            ),
                        ],
                    );
                    let vsync_label = if prefs.vsync {
                        "VSync 开"
                    } else {
                        "VSync 关"
                    };
                    let hide_label = if prefs.hide_floating_button {
                        "隐藏悬浮 开"
                    } else {
                        "隐藏悬浮 关"
                    };
                    let immersive_label = immersive_keys_label(prefs.immersive_keys);
                    let constant_label = constant_fps_label(prefs.constant_fps);
                    let full_label = if fullscreen {
                        "退出全屏 (F11)"
                    } else {
                        "全屏 (F11)"
                    };
                    place_group(
                        false,
                        "控制",
                        34,
                        &[
                            (
                                OverlayHit::ToggleVsync,
                                vsync_label,
                                72,
                                tone_if(prefs.vsync),
                            ),
                            (
                                OverlayHit::ToggleHideFloatingButton,
                                hide_label,
                                88,
                                tone_if(prefs.hide_floating_button),
                            ),
                            (
                                OverlayHit::ToggleImmersiveKeys,
                                immersive_label,
                                136,
                                tone_if(prefs.immersive_keys),
                            ),
                            (
                                OverlayHit::ToggleConstantFps,
                                constant_label,
                                136,
                                tone_if(prefs.constant_fps),
                            ),
                            (
                                OverlayHit::SendCtrlAltDel,
                                "Ctrl+Alt+Del",
                                96,
                                ButtonTone::Normal,
                            ),
                            (
                                OverlayHit::ToggleFullscreen,
                                full_label,
                                96,
                                tone_if(fullscreen),
                            ),
                            (OverlayHit::Disconnect, "断开连接", 74, ButtonTone::Danger),
                        ],
                    );

                    let needed_h = cursor_y + row_h + pad_y;
                    (needed_h, buttons, labels, telemetry_rect)
                };

                let mut panel_w = scale(820).min(max_w);
                let (mut needed_h, mut buttons, mut labels, mut telemetry_rect) = build_expanded(
                    panel_w,
                    scale(12),
                    scale(10),
                    scale(28),
                    scale(8),
                    scale(6),
                    scale(14),
                    false,
                );

                // In short or high-DPI windows, switch to compact inline packing
                // and widen up to `max_w` so audio controls + disconnect stay visible.
                if needed_h > max_panel_h {
                    panel_w = max_w;
                    let compact_pass = build_expanded(
                        panel_w,
                        scale(8).max(4),
                        scale(6).max(3),
                        scale(22).max(16),
                        scale(4).max(2),
                        scale(4).max(2),
                        scale(10).max(4),
                        true,
                    );
                    needed_h = compact_pass.0;
                    buttons = compact_pass.1;
                    labels = compact_pass.2;
                    telemetry_rect = compact_pass.3;
                }

                // Final mathematical guarantee for ultra-short viewports: scale
                // vertical coordinates proportionally into `max_panel_h` so every
                // control remains strictly inside `[0..panel_h]` and clickable.
                let panel_h = if needed_h > max_panel_h {
                    let ratio = max_panel_h as f64 / needed_h.max(1) as f64;
                    let rescale_rect = |rect: &mut PixelRect| {
                        let top = ((rect.top as f64 * ratio).floor() as i32)
                            .clamp(0, (max_panel_h - 1).max(0));
                        let bottom = ((rect.bottom as f64 * ratio).floor() as i32)
                            .max(top + 1)
                            .min(max_panel_h);
                        rect.top = top;
                        rect.bottom = bottom;
                    };
                    for button in &mut buttons {
                        rescale_rect(&mut button.rect);
                    }
                    for label in &mut labels {
                        rescale_rect(&mut label.rect);
                    }
                    if let Some(rect) = telemetry_rect.as_mut() {
                        rescale_rect(rect);
                    }
                    max_panel_h
                } else {
                    needed_h
                };

                let offset_y = margin.min((client_h - panel_h).max(0));
                let offset_x = margin.min((client_w - panel_w).max(0));
                Some(Self {
                    display,
                    offset_x,
                    offset_y,
                    width: panel_w,
                    height: panel_h,
                    buttons,
                    labels,
                    telemetry_rect,
                    telemetry_text,
                })
            }
        }
    }

    pub fn hit_test(&self, x: i32, y: i32) -> Option<OverlayHit> {
        self.buttons
            .iter()
            .find(|button| button.rect.contains(x, y))
            .map(|button| button.hit)
    }
}

/// Formats compact live telemetry for the expanded Parsec overlay bar:
/// `codec · FPS · bitrate · decode+present ms · RTT · route | Ctrl+Alt+~`
pub fn format_overlay_telemetry(status: &ViewerStatus, fallback_codec: Codec) -> String {
    let codec = status.codec.unwrap_or(fallback_codec).label();
    let fps = format!("{} FPS", status.fps);
    let bitrate = if status.kbps >= 1000 {
        format!("{:.1} Mbps", status.kbps as f64 / 1000.0)
    } else if status.kbps > 0 {
        format!("{} kbps", status.kbps)
    } else {
        "-- Mbps".to_owned()
    };
    let dp_ms = match status.decode_present_ms {
        Some(ms) => format!("{ms} ms"),
        None => "-- ms".to_owned(),
    };
    let rtt = match status.rtt_ms {
        Some(ms) => format!("RTT {ms} ms"),
        None => "RTT --".to_owned(),
    };
    let route = match status.route {
        Some(MemberPathKind::Direct) => "直连",
        Some(MemberPathKind::Relay) => "中继",
        None => match status.phase {
            ViewerPhase::Connecting | ViewerPhase::WaitingForKeyframe => "连接中",
            ViewerPhase::Switching => "切换中",
            ViewerPhase::Reconnecting => "重连中",
            ViewerPhase::Live => "路径未知",
            ViewerPhase::Closed => "已关闭",
        },
    };
    let route = match status.displays.mode_notice.as_deref() {
        Some(notice) => format!("{route} · {notice}"),
        None => route.to_owned(),
    };
    let route = if status.media_resets > 0 {
        format!("{route} · 重置 {}", status.media_resets)
    } else {
        route
    };
    let audio_segment = format_overlay_audio_segment(status);
    let route = match audio_segment {
        Some(audio) => format!("{route} · {audio}"),
        None => route,
    };
    let route = match status.ctrl_alt_del_feedback.as_ref() {
        Some(fb) if fb.at.elapsed() < std::time::Duration::from_secs(8) => {
            let note = match fb.outcome {
                CtrlAltDelOutcome::Sent => "已发送 Ctrl+Alt+Del",
                CtrlAltDelOutcome::PolicyBlocked => {
                    "Ctrl+Alt+Del 被策略阻止（需服务模式与 SoftwareSASGeneration）"
                }
                CtrlAltDelOutcome::Unavailable => "当前主机不支持 Ctrl+Alt+Del",
            };
            format!("{route} · {note}")
        }
        _ => route,
    };
    if let Some(issue) = status.last_issue {
        let note = match issue {
            StreamIssue::Denied => "未获授权",
            StreamIssue::Busy => "正在被其他设备观看",
            StreamIssue::Hardware => "硬件编解码不可用",
            StreamIssue::Interrupted => "连接中断",
            StreamIssue::InvalidMedia => "流异常",
            StreamIssue::HostFailed => "远端异常",
            StreamIssue::Connection => "连接失败",
            StreamIssue::Window => "窗口异常",
            StreamIssue::NoDisplay => "被控端无可用显示器",
        };
        return format!(
            "{codec} · {fps} · {bitrate} · {dp_ms} · {rtt} · {route} · {note} | Ctrl+Alt+~"
        );
    }
    format!("{codec} · {fps} · {bitrate} · {dp_ms} · {rtt} · {route} | Ctrl+Alt+~")
}

fn format_overlay_audio_segment(status: &ViewerStatus) -> Option<String> {
    if status.phase == ViewerPhase::Closed {
        return None;
    }
    if !status.audio_enabled || status.audio_state == AudioHostState::DisabledByViewer {
        return Some(if status.host_muted {
            "声音关(主机已静音)".to_owned()
        } else {
            "声音关".to_owned()
        });
    }
    if status.audio_playback_error.is_some() {
        return Some(if status.host_muted {
            "本地音频异常(仅画面 · 主机已静音)".to_owned()
        } else {
            "本地音频异常(仅画面)".to_owned()
        });
    }
    let mut parts = Vec::new();
    match status.audio_state {
        AudioHostState::AndroidPlaybackCapture => parts.push("音频：Android 播放捕获".to_owned()),
        AudioHostState::LinuxPipeWire => parts.push("音频：PipeWire".to_owned()),
        AudioHostState::ProcessLoopback => {
            if status.audio_bitrate_kbps > 0 {
                parts.push(format!("音频 {}k", status.audio_bitrate_kbps));
            } else {
                parts.push("音频".to_owned());
            }
            if status.audio_buffer_ms > 0 {
                parts.push(format!("缓冲 {}ms", status.audio_buffer_ms));
            }
            if status.audio_jitter_ms > 0 {
                parts.push(format!("抖动 {}ms", status.audio_jitter_ms));
            }
            if status.audio_underruns > 0 {
                parts.push(format!("欠载 {}", status.audio_underruns));
            }
            if status.host_muted {
                parts.push("主机已静音".to_owned());
            }
        }
        AudioHostState::EndpointLoopbackNoMute => {
            if status.audio_bitrate_kbps > 0 {
                parts.push(format!(
                    "兼容回环 {}k(不静音主机)",
                    status.audio_bitrate_kbps
                ));
            } else {
                parts.push("兼容回环(不静音主机)".to_owned());
            }
            if status.audio_buffer_ms > 0 {
                parts.push(format!("缓冲 {}ms", status.audio_buffer_ms));
            }
            if status.audio_jitter_ms > 0 {
                parts.push(format!("抖动 {}ms", status.audio_jitter_ms));
            }
            if status.audio_underruns > 0 {
                parts.push(format!("欠载 {}", status.audio_underruns));
            }
        }
        AudioHostState::Unavailable => {
            if status.phase != ViewerPhase::Live {
                return None;
            }
            parts.push("无音频(仅画面)".to_owned());
        }
        AudioHostState::DisabledByViewer => unreachable!(),
    }
    Some(parts.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_overlay_does_not_infer_a_direct_path() {
        let mut status = ViewerStatus {
            phase: ViewerPhase::Live,
            ..ViewerStatus::default()
        };
        assert!(format_overlay_telemetry(&status, Codec::H264).contains("路径未知"));
        status.route = Some(MemberPathKind::Direct);
        assert!(format_overlay_telemetry(&status, Codec::H264).contains("直连"));
    }

    #[test]
    fn desktop_stream_source_crop_crops_av1_alignment_padding() {
        assert_eq!(
            source_crop_rect(1920, 1088, 1920, 1080),
            PixelRect::new(0, 0, 1920, 1080)
        );
        assert_eq!(
            source_crop_rect(1920, 1082, 1920, 1080),
            PixelRect::new(0, 0, 1920, 1080)
        );
        assert_eq!(
            source_crop_rect(2560, 1440, 2560, 1440),
            PixelRect::new(0, 0, 2560, 1440)
        );
        // Oversized visible clamps to coded bounds.
        assert_eq!(
            source_crop_rect(1280, 720, 1920, 1080),
            PixelRect::new(0, 0, 1280, 720)
        );
    }

    #[test]
    fn desktop_stream_letterbox_preserves_aspect_ratio_and_centers() {
        // Exact 16:9 fit
        assert_eq!(
            letterbox_rect(1920, 1080, 1920, 1080),
            PixelRect::new(0, 0, 1920, 1080)
        );
        // 16:9 content in 21:9 ultrawide -> pillarbox left/right
        assert_eq!(
            letterbox_rect(2560, 1080, 1920, 1080),
            PixelRect::new(320, 0, 2240, 1080)
        );
        // 16:9 content in 4:3 window -> letterbox top/bottom
        assert_eq!(
            letterbox_rect(1280, 960, 1920, 1080),
            PixelRect::new(0, 120, 1280, 840)
        );
        // Pointer normalization aligns edges with letterbox bounds
        let rect = letterbox_rect(2560, 1080, 1920, 1080);
        assert_eq!(normalize_video_point(0, 0, rect), Some((0, 0)));
        assert_eq!(normalize_video_point(320, 0, rect), Some((0, 0)));
        assert_eq!(
            normalize_video_point(2239, 1079, rect),
            Some((65535, 65535))
        );
        assert_eq!(
            normalize_video_point(2559, 1079, rect),
            Some((65535, 65535))
        );
    }

    #[test]
    fn desktop_stream_vsync_present_params_respect_tearing_capability() {
        assert_eq!(
            present_params(true, true),
            PresentParams {
                sync_interval: 1,
                allow_tearing_flag: false,
            }
        );
        assert_eq!(
            present_params(true, false),
            PresentParams {
                sync_interval: 1,
                allow_tearing_flag: false,
            }
        );
        assert_eq!(
            present_params(false, true),
            PresentParams {
                sync_interval: 0,
                allow_tearing_flag: true,
            }
        );
        assert_eq!(
            present_params(false, false),
            PresentParams {
                sync_interval: 0,
                allow_tearing_flag: false,
            }
        );
    }

    #[test]
    fn desktop_stream_overlay_state_machine_supports_independent_flip_and_hotkey() {
        let mut state = OverlayState::new(false);
        assert_eq!(state.display(), OverlayDisplay::FloatingPill);
        assert!(!state.is_independent_flip_ready());

        // Click pill / Ctrl+Alt+~ expands bar
        state.toggle_expanded();
        assert_eq!(state.display(), OverlayDisplay::ExpandedBar);

        // Enabling hide_floating_button while expanded keeps bar visible until collapsed
        state.set_hide_floating_button(true);
        assert_eq!(state.display(), OverlayDisplay::ExpandedBar);

        // Entering F11 fullscreen collapses bar and hides popup -> Independent Flip ready!
        state.set_fullscreen(true);
        assert_eq!(state.display(), OverlayDisplay::Hidden);
        assert!(state.is_independent_flip_ready());

        // Ctrl+Alt+~ still summons the bar even in fullscreen with hide_floating_button ON
        state.toggle_expanded();
        assert_eq!(state.display(), OverlayDisplay::ExpandedBar);
        assert!(!state.is_independent_flip_ready());

        // Ctrl+Alt+~ again dismisses back to Hidden (Independent Flip)
        state.toggle_expanded();
        assert_eq!(state.display(), OverlayDisplay::Hidden);
        assert!(state.is_independent_flip_ready());

        // Minimizing always hides overlay, restoring returns previous state
        state.set_fullscreen(false);
        state.set_hide_floating_button(false);
        assert_eq!(state.display(), OverlayDisplay::FloatingPill);
        state.set_owner_visibility(true, true);
        assert_eq!(state.display(), OverlayDisplay::Hidden);
        state.set_owner_visibility(true, false);
        assert_eq!(state.display(), OverlayDisplay::FloatingPill);
    }

    #[test]
    fn desktop_stream_overlay_layout_hit_tests_all_controls_and_applies_updates() {
        let prefs = ViewerPrefs::default();
        let telemetry = format_overlay_telemetry(
            &ViewerStatus {
                phase: ViewerPhase::Live,
                codec: Some(Codec::Av1),
                fps: 60,
                kbps: 10_200,
                decode_present_ms: Some(2),
                route: Some(MemberPathKind::Direct),
                rtt_ms: Some(1),
                ..Default::default()
            },
            Codec::Av1,
        );
        assert!(telemetry.contains("AV1"));
        assert!(telemetry.contains("60 FPS"));
        assert!(telemetry.contains("10.2 Mbps"));
        assert!(telemetry.contains("2 ms"));
        assert!(telemetry.contains("RTT 1 ms"));
        assert!(telemetry.contains("直连"));
        assert!(telemetry.contains("Ctrl+Alt+~"));
        assert!(
            !telemetry.contains("重置"),
            "no reset suffix without resets"
        );
        let with_resets = format_overlay_telemetry(
            &ViewerStatus {
                phase: ViewerPhase::Live,
                route: Some(MemberPathKind::Direct),
                media_resets: 3,
                ..Default::default()
            },
            Codec::Av1,
        );
        assert!(with_resets.contains("直连 · 重置 3"));

        let displays = vec![test_display(1, 0, 0, true), test_display(2, 1920, 0, false)];
        let pill = OverlayLayout::build(
            OverlayDisplay::FloatingPill,
            1280,
            720,
            96,
            prefs,
            false,
            telemetry.clone(),
            &[],
            None,
        )
        .expect("pill layout");
        assert_eq!(pill.hit_test(10, 10), Some(OverlayHit::ToggleBar));

        let bar = OverlayLayout::build(
            OverlayDisplay::ExpandedBar,
            1280,
            720,
            96,
            prefs,
            false,
            telemetry,
            &displays,
            Some(2),
        )
        .expect("expanded bar layout");
        let expected_hits = [
            OverlayHit::ToggleBar,
            OverlayHit::Codec(Codec::Av1),
            OverlayHit::Codec(Codec::Hevc),
            OverlayHit::Codec(Codec::H264),
            OverlayHit::ResolutionCap(EncodeResolutionCap::Original),
            OverlayHit::ResolutionCap(EncodeResolutionCap::P1440),
            OverlayHit::ResolutionCap(EncodeResolutionCap::P1080),
            OverlayHit::ResolutionCap(EncodeResolutionCap::P720),
            OverlayHit::TargetFps(TargetFps::Fps30),
            OverlayHit::TargetFps(TargetFps::Fps60),
            OverlayHit::TargetFps(TargetFps::Fps120),
            OverlayHit::MaxBitrate(MaxBitrate::Auto),
            OverlayHit::MaxBitrate(MaxBitrate::Mbps3),
            OverlayHit::MaxBitrate(MaxBitrate::Mbps5),
            OverlayHit::MaxBitrate(MaxBitrate::Mbps10),
            OverlayHit::MaxBitrate(MaxBitrate::Mbps20),
            OverlayHit::MaxBitrate(MaxBitrate::Mbps30),
            OverlayHit::MaxBitrate(MaxBitrate::Mbps50),
            OverlayHit::HostDisplayMode(HostDisplayMode::KeepHost),
            OverlayHit::HostDisplayMode(HostDisplayMode::UseClient),
            OverlayHit::Display(1),
            OverlayHit::Display(2),
            OverlayHit::ToggleAudio,
            OverlayHit::AudioVolume(25),
            OverlayHit::AudioVolume(50),
            OverlayHit::AudioVolume(75),
            OverlayHit::AudioVolume(100),
            OverlayHit::ToggleVsync,
            OverlayHit::ToggleHideFloatingButton,
            OverlayHit::ToggleImmersiveKeys,
            OverlayHit::ToggleConstantFps,
            OverlayHit::ToggleFullscreen,
            OverlayHit::Disconnect,
        ];
        for hit in expected_hits {
            let btn = bar
                .buttons
                .iter()
                .find(|button| button.hit == hit)
                .unwrap_or_else(|| panic!("missing button for {hit:?}"));
            let cx = (btn.rect.left + btn.rect.right) / 2;
            let cy = (btn.rect.top + btn.rect.bottom) / 2;
            assert_eq!(bar.hit_test(cx, cy), Some(hit));
            assert!(btn.rect.right <= bar.width && btn.rect.bottom <= bar.height);
        }

        // Verify button actions mutate ViewerPrefs cleanly.
        assert_eq!(
            apply_overlay_hit(prefs, OverlayHit::ToggleVsync),
            OverlayAction::UpdatePrefs(ViewerPrefs {
                vsync: false,
                ..prefs
            })
        );
        assert_eq!(
            apply_overlay_hit(prefs, OverlayHit::ToggleImmersiveKeys),
            OverlayAction::UpdatePrefs(ViewerPrefs {
                immersive_keys: true,
                ..prefs
            })
        );
        assert_eq!(
            apply_overlay_hit(prefs, OverlayHit::ToggleConstantFps),
            OverlayAction::UpdatePrefs(ViewerPrefs {
                constant_fps: !prefs.constant_fps,
                ..prefs
            })
        );
        assert_eq!(constant_fps_label(false), "恒定帧率 · 已关闭");
        assert_eq!(constant_fps_label(true), "恒定帧率 · 已开启");
        assert_eq!(immersive_keys_label(false), "沉浸热键 · 已关闭");
        assert_eq!(immersive_keys_label(true), "沉浸热键 · 已开启");
        assert_eq!(host_mute_label(true), "被观看时自动静音本机扬声器 · 已开启");
        assert_eq!(
            host_mute_label(false),
            "被观看时自动静音本机扬声器 · 已关闭"
        );
        assert_eq!(viewer_sound_label(true), "声音：开");
        assert_eq!(viewer_sound_label(false), "声音：关");
        assert_eq!(
            apply_overlay_hit(prefs, OverlayHit::ToggleAudio),
            OverlayAction::UpdatePrefs(ViewerPrefs {
                audio_enabled: false,
                ..prefs
            })
        );
        assert_eq!(
            apply_overlay_hit(prefs, OverlayHit::AudioVolume(50)),
            OverlayAction::UpdatePrefs(ViewerPrefs {
                audio_volume_percent: 50,
                ..prefs
            })
        );
        let audio_telemetry = format_overlay_telemetry(
            &ViewerStatus {
                phase: ViewerPhase::Live,
                codec: Some(Codec::Av1),
                fps: 60,
                kbps: 10_200,
                audio_state: AudioHostState::ProcessLoopback,
                audio_bitrate_kbps: 96,
                audio_jitter_ms: 24,
                audio_underruns: 1,
                host_muted: true,
                audio_enabled: true,
                audio_volume_percent: 75,
                ..Default::default()
            },
            Codec::Av1,
        );
        assert!(audio_telemetry.contains("音频 96k"), "{audio_telemetry}");
        assert!(audio_telemetry.contains("抖动 24ms"), "{audio_telemetry}");
        assert!(audio_telemetry.contains("欠载 1"), "{audio_telemetry}");
        assert!(audio_telemetry.contains("主机已静音"), "{audio_telemetry}");
        let legacy_telemetry = format_overlay_telemetry(
            &ViewerStatus {
                phase: ViewerPhase::Live,
                audio_state: AudioHostState::EndpointLoopbackNoMute,
                host_muted: false,
                audio_enabled: true,
                ..Default::default()
            },
            Codec::H264,
        );
        assert!(
            legacy_telemetry.contains("兼容回环(不静音主机)"),
            "{legacy_telemetry}"
        );
        let no_audio_telemetry = format_overlay_telemetry(
            &ViewerStatus {
                phase: ViewerPhase::Live,
                audio_state: AudioHostState::Unavailable,
                audio_enabled: true,
                ..Default::default()
            },
            Codec::H264,
        );
        assert!(
            no_audio_telemetry.contains("无音频(仅画面)"),
            "{no_audio_telemetry}"
        );
        assert_eq!(
            apply_overlay_hit(prefs, OverlayHit::ToggleHideFloatingButton),
            OverlayAction::UpdatePrefs(ViewerPrefs {
                hide_floating_button: true,
                ..prefs
            })
        );
        assert_eq!(
            apply_overlay_hit(prefs, OverlayHit::MaxBitrate(MaxBitrate::Mbps50)),
            OverlayAction::UpdatePrefs(ViewerPrefs {
                max_bitrate: MaxBitrate::Mbps50,
                ..prefs
            })
        );
        assert_eq!(
            apply_overlay_hit(prefs, OverlayHit::Disconnect),
            OverlayAction::Disconnect
        );
        // Host resolution mode is independent of the encode-resolution cap.
        assert_eq!(
            apply_overlay_hit(
                prefs,
                OverlayHit::HostDisplayMode(HostDisplayMode::UseClient)
            ),
            OverlayAction::UpdatePrefs(ViewerPrefs {
                host_display_mode: HostDisplayMode::UseClient,
                ..prefs
            })
        );
        assert_eq!(
            apply_overlay_hit(prefs, OverlayHit::Display(2)),
            OverlayAction::SelectDisplay(2)
        );
        let active = bar
            .buttons
            .iter()
            .find(|button| button.hit == OverlayHit::Display(2))
            .expect("display button");
        assert_eq!(active.tone, ButtonTone::Selected);
        assert!(bar.labels.iter().any(|label| label.text == "主机分辨率"));
        assert!(bar.labels.iter().any(|label| label.text == "分辨率上限"));
    }

    #[test]
    fn expanded_overlay_keeps_audio_and_disconnect_inside_bounds_on_compact_and_high_dpi_viewports()
    {
        let prefs = ViewerPrefs::default();
        let displays = vec![test_display(1, 0, 0, true), test_display(2, 1920, 0, false)];
        let status = ViewerStatus {
            phase: ViewerPhase::Live,
            codec: Some(Codec::H264),
            fps: 60,
            kbps: 12_000,
            audio_state: AudioHostState::ProcessLoopback,
            audio_bitrate_kbps: 128,
            audio_buffer_ms: 40,
            audio_jitter_ms: 12,
            audio_underruns: 0,
            host_muted: true,
            audio_enabled: true,
            audio_volume_percent: 100,
            ..Default::default()
        };
        let telemetry = format_overlay_telemetry(&status, Codec::H264);
        assert!(telemetry.contains("缓冲 40ms"), "{telemetry}");

        // Local viewer audio degradation is reported distinctly while keeping remote host mute.
        let local_err = format_overlay_telemetry(
            &ViewerStatus {
                audio_playback_error: Some("no speaker".into()),
                ..status.clone()
            },
            Codec::H264,
        );
        assert!(
            local_err.contains("本地音频异常(仅画面 · 主机已静音)"),
            "{local_err}"
        );

        for (w, h, dpi) in [(800, 420, 96), (960, 540, 144), (640, 320, 144)] {
            let layout = OverlayLayout::build(
                OverlayDisplay::ExpandedBar,
                w,
                h,
                dpi,
                prefs,
                false,
                telemetry.clone(),
                &displays,
                Some(1),
            )
            .expect("expanded layout");
            assert!(
                layout.offset_y + layout.height <= h,
                "panel height overflow at {w}x{h}@{dpi}: offset_y={} height={}",
                layout.offset_y,
                layout.height
            );
            assert!(
                layout.offset_x + layout.width <= w,
                "panel width overflow at {w}x{h}@{dpi}: offset_x={} width={}",
                layout.offset_x,
                layout.width
            );
            for required in [
                OverlayHit::ToggleAudio,
                OverlayHit::AudioVolume(25),
                OverlayHit::AudioVolume(100),
                OverlayHit::SendCtrlAltDel,
                OverlayHit::Disconnect,
            ] {
                let btn = layout
                    .buttons
                    .iter()
                    .find(|b| b.hit == required)
                    .unwrap_or_else(|| panic!("missing {required:?} at {w}x{h}@{dpi}"));
                assert!(
                    btn.rect.left >= 0
                        && btn.rect.right <= layout.width
                        && btn.rect.top >= 0
                        && btn.rect.bottom <= layout.height
                        && btn.rect.bottom > btn.rect.top,
                    "button {required:?} out of bounds at {w}x{h}@{dpi}: {:?} vs {}x{}",
                    btn.rect,
                    layout.width,
                    layout.height
                );
                let cx = (btn.rect.left + btn.rect.right) / 2;
                let cy = (btn.rect.top + btn.rect.bottom) / 2;
                assert_eq!(
                    layout.hit_test(cx, cy),
                    Some(required),
                    "button {required:?} not clickable at center ({cx},{cy}) for {w}x{h}@{dpi}"
                );
            }
        }
    }

    #[test]
    fn send_ctrl_alt_del_overlay_action_and_telemetry_feedback() {
        let prefs = ViewerPrefs::default();
        assert_eq!(overlay_hit_patch(prefs, OverlayHit::SendCtrlAltDel), None);
        assert_eq!(
            apply_overlay_hit(prefs, OverlayHit::SendCtrlAltDel),
            OverlayAction::SendCtrlAltDel
        );

        let now = std::time::Instant::now();
        let sent = format_overlay_telemetry(
            &ViewerStatus {
                phase: ViewerPhase::Live,
                ctrl_alt_del_feedback: Some(super::super::CtrlAltDelFeedback {
                    outcome: CtrlAltDelOutcome::Sent,
                    detail: None,
                    at: now,
                }),
                ..Default::default()
            },
            Codec::H264,
        );
        assert!(sent.contains("已发送 Ctrl+Alt+Del"), "{sent}");

        let blocked = format_overlay_telemetry(
            &ViewerStatus {
                phase: ViewerPhase::Live,
                ctrl_alt_del_feedback: Some(super::super::CtrlAltDelFeedback {
                    outcome: CtrlAltDelOutcome::PolicyBlocked,
                    detail: Some("policy".into()),
                    at: now,
                }),
                ..Default::default()
            },
            Codec::H264,
        );
        assert!(
            blocked.contains("Ctrl+Alt+Del 被策略阻止（需服务模式与 SoftwareSASGeneration）"),
            "{blocked}"
        );

        let unavailable = format_overlay_telemetry(
            &ViewerStatus {
                phase: ViewerPhase::Live,
                ctrl_alt_del_feedback: Some(super::super::CtrlAltDelFeedback {
                    outcome: CtrlAltDelOutcome::Unavailable,
                    detail: None,
                    at: now,
                }),
                ..Default::default()
            },
            Codec::H264,
        );
        assert!(
            unavailable.contains("当前主机不支持 Ctrl+Alt+Del"),
            "{unavailable}"
        );
    }

    fn test_display(id: u32, x: i32, y: i32, primary: bool) -> DisplayDescriptor {
        DisplayDescriptor {
            id,
            name: format!("显示器 {id}"),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            origin_x: x,
            origin_y: y,
            primary,
            device_name: format!("\\\\.\\DISPLAY{id}"),
        }
    }
}

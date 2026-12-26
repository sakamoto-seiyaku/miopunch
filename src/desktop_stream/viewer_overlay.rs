//! Cross-platform geometry, VSync present-mode rules, unified MioCube floating
//! orb + dropdown menu state machine, click-through performance OSD layout,
//! hit-testing, and telemetry formatting for the desktop stream viewer.

use std::time::{Duration, Instant};

use crate::path_selection::MemberPathKind;

use super::{
    AudioHostState, Codec, CtrlAltDelOutcome, DisplayDescriptor, EncodeResolutionCap,
    HostDisplayMode, MaxBitrate, StreamIssue, TargetFps, ViewerPhase, ViewerPrefs,
    ViewerPrefsPatch, ViewerStatus,
};

/// Logical (96-DPI) diameter of the circular Mio floating orb.
pub const ORB_DIAMETER_LOGICAL: i32 = 34;
/// Default logical margin from the viewer client edges for orb, menu, and OSD.
pub const ORB_MARGIN_LOGICAL: i32 = 12;
/// Pointer travel distance (`<= 5px`) treated as a click instead of a drag.
pub const ORB_DRAG_THRESHOLD_PX: i32 = 5;
/// Logical width of the unified dropdown menu panel.
pub const MENU_WIDTH_LOGICAL: i32 = 248;
/// Logical vertical gap between the floating orb and its anchored dropdown menu.
pub const MENU_GAP_LOGICAL: i32 = 8;
/// Logical margin from client edges for the click-through performance OSD strip.
pub const OSD_MARGIN_LOGICAL: i32 = 12;
/// Logical height of the single-line performance OSD strip.
pub const OSD_HEIGHT_LOGICAL: i32 = 24;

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

    pub const fn translated(self, dx: i32, dy: i32) -> Self {
        Self {
            left: self.left + dx,
            top: self.top + dy,
            right: self.right + dx,
            bottom: self.bottom + dy,
        }
    }

    pub const fn intersects(self, other: Self) -> bool {
        self.left < other.right
            && self.right > other.left
            && self.top < other.bottom
            && self.bottom > other.top
    }
}

#[inline]
fn scale_px(logical: i32, dpi: u32) -> i32 {
    let dpi = i64::from(dpi.max(96));
    ((i64::from(logical) * dpi + 48) / 96).max(1) as i32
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

/// Active navigation page inside the unified dropdown menu.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OverlayMenuPage {
    #[default]
    Root,
    Displays,
    Quality,
}

/// Corner hosting the independent click-through performance OSD strip.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OsdCorner {
    TopRight,
    TopLeft,
}

/// Local keyboard shortcut recognized by the overlay layer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverlayShortcut {
    ToggleFullscreen,
    ToggleMenu,
    ToggleOsd,
}

/// Outcome of inspecting a local `Ctrl+Alt+Shift+S` key event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OsdHotkeyDecision {
    /// Not our shortcut — forward the key event normally to the remote host.
    Forward,
    /// Consume locally without toggling (key auto-repeat or held key-up).
    Swallow,
    /// Consume locally and toggle `OverlayState::osd_enabled`.
    ToggleOsd,
}

/// Tracks a `Ctrl+Alt+Shift+S` press so auto-repeat and key-up stay local
/// and never leak `S` to the remote host even if modifiers are released first.
pub fn handle_osd_hotkey(
    local_osd_key: &mut bool,
    down: bool,
    repeat: bool,
    ctrl: bool,
    alt: bool,
    shift: bool,
) -> OsdHotkeyDecision {
    if down && !repeat {
        *local_osd_key = false;
    }
    if *local_osd_key {
        *local_osd_key = down;
        return OsdHotkeyDecision::Swallow;
    }
    if down && ctrl && alt && shift {
        if repeat {
            OsdHotkeyDecision::Swallow
        } else {
            *local_osd_key = true;
            OsdHotkeyDecision::ToggleOsd
        }
    } else {
        OsdHotkeyDecision::Forward
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverlayDisplay {
    /// Popup window is hidden (`SW_HIDE`) so borderless fullscreen (`F11`)
    /// runs unobstructed in DWM Independent Flip mode.
    Hidden,
    /// Only the compact `34×34` circular Mio floating orb is displayed.
    FloatingPill,
    /// Circular Mio floating orb + anchored `248px` dropdown menu are displayed.
    ExpandedBar,
}

const LAG_ACTIVATE_DURATION: Duration = Duration::from_secs(4);
const RECONNECT_ACTIVATE_DURATION: Duration = Duration::from_secs(2);
const LAG_RECOVER_DURATION: Duration = Duration::from_secs(2);
const JITTER_WINDOW_SECS: usize = 4;

/// Concise 4-5 character viewer-side lag attribution cause, ordered by priority.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum LagReason {
    Reconnecting = 0,
    HostEncodeBusy = 1,
    LocalDecodeSlow = 2,
    RelaySlow = 3,
    NetworkJitter = 4,
}

impl LagReason {
    pub const fn bit(self) -> u8 {
        1u8 << (self as u8)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Reconnecting => "正在重连",
            Self::HostEncodeBusy => "对方编码满",
            Self::LocalDecodeSlow => "本机解码慢",
            Self::RelaySlow => "中转较慢",
            Self::NetworkJitter => "网络波动",
        }
    }
}

/// Active viewer-side lag attribution badge payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LagHint {
    pub reason: LagReason,
    /// Optional RTT in ms attached only when compactly relevant (e.g. `中转较慢 · 168ms`).
    pub rtt_ms: Option<u64>,
}

impl LagHint {
    pub fn label(self) -> String {
        match (self.reason, self.rtt_ms) {
            (LagReason::RelaySlow | LagReason::NetworkJitter, Some(ms)) if ms > 0 => {
                format!("{} · {ms}ms", self.reason.label())
            }
            _ => self.reason.label().to_owned(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct RollingDeltaWindow {
    last_total: Option<u64>,
    head_at: Option<Instant>,
    buckets: [u32; JITTER_WINDOW_SECS],
}

impl RollingDeltaWindow {
    fn reset(&mut self) {
        self.last_total = None;
        self.head_at = None;
        self.buckets = [0; JITTER_WINDOW_SECS];
    }

    fn record(&mut self, total: u64, now: Instant) {
        match self.head_at {
            None => {
                self.head_at = Some(now);
            }
            Some(head) => {
                let secs = now.saturating_duration_since(head).as_secs() as usize;
                if secs >= JITTER_WINDOW_SECS {
                    self.buckets = [0; JITTER_WINDOW_SECS];
                    self.head_at = Some(now);
                } else if secs > 0 {
                    for i in (secs..JITTER_WINDOW_SECS).rev() {
                        self.buckets[i] = self.buckets[i - secs];
                    }
                    for slot in &mut self.buckets[..secs] {
                        *slot = 0;
                    }
                    self.head_at = Some(head + Duration::from_secs(secs as u64));
                }
            }
        }
        if let Some(prev) = self.last_total {
            if total > prev {
                let delta = (total - prev).min(u64::from(u32::MAX)) as u32;
                self.buckets[0] = self.buckets[0].saturating_add(delta);
            } else if total < prev {
                self.buckets = [0; JITTER_WINDOW_SECS];
                self.head_at = Some(now);
            }
        }
        self.last_total = Some(total);
    }

    fn sum(&self) -> u32 {
        self.buckets
            .iter()
            .copied()
            .fold(0u32, u32::saturating_add)
    }

    fn active_seconds(&self) -> usize {
        self.buckets.iter().filter(|&&v| v > 0).count()
    }
}

/// Debounced viewer-side lag attribution classifier with per-session `×` dismissal.
///
/// - Activates only after continuous degradation (`> 2s` for `Reconnecting`,
///   `>= 4s` for all live stream degradations).
/// - Clears automatically after `>= 2s` of healthy telemetry.
/// - Zero hints during normal playback, static low-FPS screens, fast relay
///   (`< 80ms`), or normal 60 Hz VSync waits (`decode_present_us ~ 8-16ms` with 0 drops).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LagClassifier {
    active: Option<LagHint>,
    pending_reason: Option<LagReason>,
    pending_since: Option<Instant>,
    healthy_since: Option<Instant>,
    dismissed_mask: u8,
    media_resets: RollingDeltaWindow,
    audio_underruns: RollingDeltaWindow,
}

impl LagClassifier {
    pub const fn new() -> Self {
        Self {
            active: None,
            pending_reason: None,
            pending_since: None,
            healthy_since: None,
            dismissed_mask: 0,
            media_resets: RollingDeltaWindow {
                last_total: None,
                head_at: None,
                buckets: [0; JITTER_WINDOW_SECS],
            },
            audio_underruns: RollingDeltaWindow {
                last_total: None,
                head_at: None,
                buckets: [0; JITTER_WINDOW_SECS],
            },
        }
    }

    pub fn reset_session(&mut self) {
        self.active = None;
        self.pending_reason = None;
        self.pending_since = None;
        self.healthy_since = None;
        self.dismissed_mask = 0;
        self.media_resets.reset();
        self.audio_underruns.reset();
    }

    pub fn dismiss(&mut self, reason: LagReason) {
        self.dismissed_mask |= reason.bit();
    }

    pub fn is_dismissed(&self, reason: LagReason) -> bool {
        (self.dismissed_mask & reason.bit()) != 0
    }

    pub fn visible_hint(&self) -> Option<LagHint> {
        let hint = self.active?;
        if self.is_dismissed(hint.reason) {
            None
        } else {
            Some(hint)
        }
    }

    pub fn observe(
        &mut self,
        status: &ViewerStatus,
        prefs: ViewerPrefs,
        recent_decode_drops: usize,
        now: Instant,
    ) -> Option<LagHint> {
        if matches!(status.phase, ViewerPhase::Closed | ViewerPhase::Connecting) {
            self.reset_session();
            return None;
        }
        if matches!(
            status.phase,
            ViewerPhase::WaitingForKeyframe | ViewerPhase::Switching
        ) {
            self.media_resets.record(status.media_resets, now);
            self.audio_underruns.record(status.audio_underruns, now);
            self.pending_reason = None;
            self.pending_since = None;
            return self.visible_hint();
        }

        self.media_resets.record(status.media_resets, now);
        self.audio_underruns.record(status.audio_underruns, now);

        let candidate = self.classify_instant(status, prefs, recent_decode_drops);
        match candidate {
            Some((reason, rtt_ms)) => {
                self.healthy_since = None;
                if self.active.is_some_and(|hint| hint.reason == reason) {
                    self.active = Some(LagHint { reason, rtt_ms });
                    self.pending_reason = None;
                    self.pending_since = None;
                } else {
                    if self.pending_reason != Some(reason) {
                        self.pending_reason = Some(reason);
                        self.pending_since = Some(now);
                    }
                    let since = self.pending_since.unwrap_or(now);
                    let elapsed = now.saturating_duration_since(since);
                    let ready = match reason {
                        LagReason::Reconnecting => elapsed > RECONNECT_ACTIVATE_DURATION,
                        _ => elapsed >= LAG_ACTIVATE_DURATION,
                    };
                    if ready {
                        self.active = Some(LagHint { reason, rtt_ms });
                        self.pending_reason = None;
                        self.pending_since = None;
                    }
                }
            }
            None => {
                self.pending_reason = None;
                self.pending_since = None;
                if self.active.is_some() {
                    let healthy_since = *self.healthy_since.get_or_insert(now);
                    if now.saturating_duration_since(healthy_since) >= LAG_RECOVER_DURATION {
                        self.active = None;
                        self.healthy_since = None;
                    }
                }
            }
        }
        self.visible_hint()
    }

    fn classify_instant(
        &self,
        status: &ViewerStatus,
        prefs: ViewerPrefs,
        recent_decode_drops: usize,
    ) -> Option<(LagReason, Option<u64>)> {
        if status.phase == ViewerPhase::Reconnecting {
            return Some((LagReason::Reconnecting, None));
        }
        if status.phase != ViewerPhase::Live {
            return None;
        }

        let relay_slow =
            status.route == Some(MemberPathKind::Relay) && status.rtt_ms.is_some_and(|ms| ms >= 80);
        let direct_slow = status.route == Some(MemberPathKind::Direct)
            && status.rtt_ms.is_some_and(|ms| ms >= 150);
        let resets_growing = self.media_resets.sum() > 0;
        let audio_surging =
            self.audio_underruns.sum() >= 6 && self.audio_underruns.active_seconds() >= 2;
        let rtt_normal = !relay_slow && !direct_slow && status.rtt_ms.is_none_or(|ms| ms < 150);

        let target_fps = prefs.normalized().target_fps.as_u32().max(1);
        let frame_budget_us = 1_000_000u64 / u64::from(target_fps);
        let min_encode_us = if target_fps >= 120 { 7_500 } else { 12_000 };
        let fps_noticeably_low =
            status.fps > 0 && (status.fps as u64).saturating_mul(100) < u64::from(target_fps) * 85;
        let host_encode_busy = rtt_normal
            && !resets_growing
            && fps_noticeably_low
            && status.encode_us.is_some_and(|us| {
                us >= min_encode_us
                    && us.saturating_mul(100) >= frame_budget_us.saturating_mul(85)
            });
        if host_encode_busy {
            return Some((LagReason::HostEncodeBusy, None));
        }

        // Never treat VSync Present wait time (`decode_present_us ~ 8-16ms`) as decode bottleneck.
        let local_decode_slow = recent_decode_drops >= 6
            || (!prefs.vsync && status.decode_present_us.is_some_and(|us| us >= 22_000));
        if local_decode_slow {
            return Some((LagReason::LocalDecodeSlow, None));
        }

        if relay_slow {
            return Some((LagReason::RelaySlow, status.rtt_ms));
        }

        if direct_slow || resets_growing || audio_surging {
            return Some((
                LagReason::NetworkJitter,
                if direct_slow { status.rtt_ms } else { None },
            ));
        }

        None
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OverlayState {
    pub expanded: bool,
    pub menu_page: OverlayMenuPage,
    pub fullscreen: bool,
    pub hide_floating_button: bool,
    pub minimized: bool,
    pub owner_visible: bool,
    /// Independent click-through performance OSD toggle (`Ctrl+Alt+Shift+S`).
    pub osd_enabled: bool,
    /// Free-floating orb X position in basis points (`0..=10000`); `None` = default top-left margin.
    pub orb_x_bps: Option<u16>,
    /// Free-floating orb Y position in basis points (`0..=10000`); `None` = default top-left margin.
    pub orb_y_bps: Option<u16>,
    /// Live physical client X coordinate of the orb top-left while actively dragging.
    drag_client_x: i32,
    /// Live physical client Y coordinate of the orb top-left while actively dragging.
    drag_client_y: i32,
    /// True while the user is actively dragging the floating orb.
    pub orb_dragging: bool,
    /// Debounced lag attribution classifier & per-session `×` dismissal state.
    lag: LagClassifier,
}

impl OverlayState {
    pub fn new(hide_floating_button: bool) -> Self {
        Self {
            expanded: false,
            menu_page: OverlayMenuPage::Root,
            fullscreen: false,
            hide_floating_button,
            minimized: false,
            owner_visible: true,
            osd_enabled: false,
            orb_x_bps: None,
            orb_y_bps: None,
            drag_client_x: ORB_MARGIN_LOGICAL,
            drag_client_y: ORB_MARGIN_LOGICAL,
            orb_dragging: false,
            lag: LagClassifier::new(),
        }
    }

    /// Initializes overlay state from persisted viewer preferences.
    pub fn from_prefs(prefs: &ViewerPrefs) -> Self {
        let mut state = Self::new(prefs.hide_floating_button);
        state.apply_persisted_prefs(prefs);
        state
    }

    /// Synchronizes persisted preferences (`hide_floating_button`, `osd_enabled`,
    /// and free-floating orb coordinates). While actively dragging, persisted orb
    /// coordinates are ignored so the orb never jumps under the pointer.
    pub fn apply_persisted_prefs(&mut self, prefs: &ViewerPrefs) {
        self.hide_floating_button = prefs.hide_floating_button;
        self.osd_enabled = prefs.osd_enabled;
        if !self.orb_dragging {
            self.orb_x_bps = prefs.orb_x_bps.map(ViewerPrefs::clamp_orb_bps);
            self.orb_y_bps = prefs.orb_y_bps.map(ViewerPrefs::clamp_orb_bps);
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

    /// True when the independent click-through performance OSD should be rendered.
    pub fn show_osd(&self) -> bool {
        self.owner_visible && !self.minimized && self.osd_enabled
    }

    pub fn toggle_expanded(&mut self) {
        self.expanded = !self.expanded;
        self.menu_page = OverlayMenuPage::Root;
    }

    pub fn set_expanded(&mut self, expanded: bool) {
        self.expanded = expanded;
        self.menu_page = OverlayMenuPage::Root;
    }

    pub fn set_menu_page(&mut self, page: OverlayMenuPage) {
        self.menu_page = page;
    }

    pub fn toggle_osd(&mut self) {
        self.osd_enabled = !self.osd_enabled;
    }

    pub fn set_osd_enabled(&mut self, enabled: bool) {
        self.osd_enabled = enabled;
    }

    pub fn set_fullscreen(&mut self, fullscreen: bool) {
        self.fullscreen = fullscreen;
        if fullscreen {
            self.expanded = false;
            self.menu_page = OverlayMenuPage::Root;
        }
    }

    pub fn set_hide_floating_button(&mut self, hide: bool) {
        self.hide_floating_button = hide;
    }

    pub fn set_owner_visibility(&mut self, visible: bool, minimized: bool) {
        self.owner_visible = visible;
        self.minimized = minimized;
    }

    /// Returns `true` when pointer delta `(dx, dy)` exceeds the click threshold
    /// (`> 5px`) and should initiate an orb drag rather than a click toggle.
    pub const fn is_drag_distance(dx: i32, dy: i32) -> bool {
        let dist_sq = dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy));
        dist_sq > ORB_DRAG_THRESHOLD_PX * ORB_DRAG_THRESHOLD_PX
    }

    /// Updates the floating orb position while dragging, clamped inside the
    /// viewer client area. Collapses any open dropdown menu as soon as dragging starts.
    pub fn drag_orb_to(
        &mut self,
        client_x: i32,
        client_y: i32,
        client_w: i32,
        client_h: i32,
        dpi: u32,
    ) {
        let orb_px = scale_px(ORB_DIAMETER_LOGICAL, dpi)
            .min(client_w.max(1))
            .min(client_h.max(1));
        let max_x = (client_w - orb_px).max(0);
        let max_y = (client_h - orb_px).max(0);
        self.drag_client_x = client_x.clamp(0, max_x);
        self.drag_client_y = client_y.clamp(0, max_y);
        self.orb_dragging = true;
        if self.expanded {
            self.expanded = false;
            self.menu_page = OverlayMenuPage::Root;
        }
    }

    /// Completes a free-floating orb drag without edge snapping: clamps inside
    /// the safe viewer client margin, updates `(orb_x_bps, orb_y_bps)`, and
    /// returns the persistence patch `ViewerPrefsPatch::OrbPosition`.
    pub fn finish_orb_drag(
        &mut self,
        client_w: i32,
        client_h: i32,
        dpi: u32,
    ) -> ViewerPrefsPatch {
        let orb_px = scale_px(ORB_DIAMETER_LOGICAL, dpi)
            .min(client_w.max(1))
            .min(client_h.max(1));
        let margin = scale_px(ORB_MARGIN_LOGICAL, dpi);
        let min_x = margin.min((client_w - orb_px).max(0));
        let max_x = (client_w - margin - orb_px).max(min_x);
        let min_y = margin.min((client_h - orb_px).max(0));
        let max_y = (client_h - margin - orb_px).max(min_y);

        let (raw_x, raw_y) = if self.orb_dragging {
            (self.drag_client_x, self.drag_client_y)
        } else {
            let current = self.resolved_orb_rect(client_w, client_h, dpi);
            (current.left, current.top)
        };
        let clamped_x = raw_x.clamp(min_x, max_x);
        let clamped_y = raw_y.clamp(min_y, max_y);
        let x_ratio = if max_x > min_x {
            (clamped_x - min_x) as f32 / (max_x - min_x) as f32
        } else {
            0.0
        };
        let y_ratio = if max_y > min_y {
            (clamped_y - min_y) as f32 / (max_y - min_y) as f32
        } else {
            0.0
        };
        let x_bps = ViewerPrefs::ratio_to_orb_bps(x_ratio);
        let y_bps = ViewerPrefs::ratio_to_orb_bps(y_ratio);
        self.orb_x_bps = Some(x_bps);
        self.orb_y_bps = Some(y_bps);
        self.drag_client_x = clamped_x;
        self.drag_client_y = clamped_y;
        self.orb_dragging = false;
        ViewerPrefsPatch::OrbPosition { x_bps, y_bps }
    }

    /// Computes the physical pixel rectangle of the `34×34` free-floating orb
    /// inside the viewer client area `(0, 0, client_w, client_h)`.
    pub fn resolved_orb_rect(&self, client_w: i32, client_h: i32, dpi: u32) -> PixelRect {
        let orb_px = scale_px(ORB_DIAMETER_LOGICAL, dpi)
            .min(client_w.max(1))
            .min(client_h.max(1));
        let (x, y) = if self.orb_dragging {
            let max_x = (client_w - orb_px).max(0);
            let max_y = (client_h - orb_px).max(0);
            (
                self.drag_client_x.clamp(0, max_x),
                self.drag_client_y.clamp(0, max_y),
            )
        } else {
            let margin = scale_px(ORB_MARGIN_LOGICAL, dpi);
            let min_x = margin.min((client_w - orb_px).max(0));
            let max_x = (client_w - margin - orb_px).max(min_x);
            let min_y = margin.min((client_h - orb_px).max(0));
            let max_y = (client_h - margin - orb_px).max(min_y);
            let x = match self.orb_x_bps {
                Some(bps) => {
                    let ratio = ViewerPrefs::orb_bps_to_ratio(bps);
                    (min_x + ((max_x - min_x) as f32 * ratio).round() as i32).clamp(min_x, max_x)
                }
                None => min_x,
            };
            let y = match self.orb_y_bps {
                Some(bps) => {
                    let ratio = ViewerPrefs::orb_bps_to_ratio(bps);
                    (min_y + ((max_y - min_y) as f32 * ratio).round() as i32).clamp(min_y, max_y)
                }
                None => min_y,
            };
            (x, y)
        };
        PixelRect::new(x, y, x + orb_px, y + orb_px)
    }

    /// Alias of [`Self::resolved_orb_rect`] for callers computing orb placement.
    pub fn orb_rect(&self, client_w: i32, client_h: i32, dpi: u32) -> PixelRect {
        self.resolved_orb_rect(client_w, client_h, dpi)
    }

    /// Resolves which top corner should host the click-through performance OSD
    /// given the candidate top-right OSD rectangle. Defaults to `TopRight`,
    /// automatically dodging to `TopLeft` only when the free-floating orb
    /// intersects the top-right OSD region (expanded by a 12-logical-px guard).
    pub fn osd_corner_for_rect(
        &self,
        client_w: i32,
        client_h: i32,
        dpi: u32,
        top_right_osd: PixelRect,
    ) -> OsdCorner {
        let orb = self.resolved_orb_rect(client_w, client_h, dpi);
        let pad = scale_px(OSD_MARGIN_LOGICAL, dpi);
        let guard = PixelRect::new(
            top_right_osd.left - pad,
            top_right_osd.top - pad,
            top_right_osd.right + pad,
            top_right_osd.bottom + pad,
        );
        if orb.intersects(guard) {
            OsdCorner::TopLeft
        } else {
            OsdCorner::TopRight
        }
    }

    /// Resolves which top corner should host the click-through performance OSD
    /// using the standard top-right OSD footprint.
    pub fn osd_corner(&self, client_w: i32, client_h: i32, dpi: u32) -> OsdCorner {
        let margin = scale_px(OSD_MARGIN_LOGICAL, dpi);
        let height = scale_px(OSD_HEIGHT_LOGICAL, dpi).min(client_h.max(1));
        let max_w = (client_w - margin * 2).max(1);
        let width = scale_px(360, dpi).min(max_w);
        let top = margin.min((client_h - height).max(0));
        let left = (client_w - margin - width).max(0);
        self.osd_corner_for_rect(
            client_w,
            client_h,
            dpi,
            PixelRect::new(left, top, left + width, top + height),
        )
    }

    /// True when the viewer is in borderless fullscreen with no overlay popup
    /// or OSD shown over the swap chain, enabling DWM Independent Flip.
    pub fn is_independent_flip_ready(&self) -> bool {
        self.fullscreen && self.display() == OverlayDisplay::Hidden && !self.show_osd()
    }

    /// Feeds the latest playback metrics into the viewer-side lag attribution classifier.
    pub fn observe_stream_health(
        &mut self,
        status: &ViewerStatus,
        prefs: ViewerPrefs,
        recent_decode_drops: usize,
        now: Instant,
    ) -> Option<LagHint> {
        self.lag.observe(status, prefs, recent_decode_drops, now)
    }

    /// Returns the currently active, non-dismissed lag attribution hint, if any.
    pub fn active_lag_hint(&self) -> Option<LagHint> {
        self.lag.visible_hint()
    }

    /// Silences `reason` for the remainder of the current viewing session (`×` button).
    pub fn dismiss_lag_hint(&mut self, reason: LagReason) {
        self.lag.dismiss(reason);
    }

    /// Returns `true` if `reason` has already been silenced in the current viewing session.
    pub fn is_lag_hint_dismissed(&self, reason: LagReason) -> bool {
        self.lag.is_dismissed(reason)
    }

    /// Resets session-scoped lag attribution & dismissal state when a session ends.
    pub fn reset_lag_session(&mut self) {
        self.lag.reset_session();
    }

    /// Handles session-local overlay hits (such as clicking `×` on a lag hint).
    /// Returns `true` when the hit was consumed locally without emitting a host action.
    pub fn handle_local_hit(&mut self, hit: OverlayHit) -> bool {
        match hit {
            OverlayHit::DismissLagHint(reason) => {
                self.dismiss_lag_hint(reason);
                true
            }
            _ => false,
        }
    }
}

/// Returns whether `codec` should be selectable given the host's advertised
/// `supported_codecs`. An empty list means capability info is unknown (all enabled).
pub fn is_codec_supported(codec: Codec, supported_codecs: &[Codec]) -> bool {
    supported_codecs.is_empty() || supported_codecs.contains(&codec)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverlayHit {
    ToggleBar,
    OpenPage(OverlayMenuPage),
    ToggleOsd,
    Codec(Codec),
    ResolutionCap(EncodeResolutionCap),
    TargetFps(TargetFps),
    MaxBitrate(MaxBitrate),
    HostDisplayMode(HostDisplayMode),
    /// Switch the captured host display (`DisplayDescriptor::id`).
    Display(u32),
    ToggleVsync,
    /// Optional immersive system-key passthrough (`沉浸热键`).
    ToggleImmersiveKeys,
    /// Parsec-style constant FPS (`恒定帧率`), hot-applied via `UpdateSettings`.
    ToggleConstantFps,
    /// Send Windows Secure Attention Sequence (`Ctrl+Alt+Del`) to the host.
    SendCtrlAltDel,
    /// Dismiss an active lag attribution hint (`×`) for the current viewing session.
    DismissLagHint(LagReason),
    ToggleFullscreen,
    Disconnect,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverlayAction {
    ToggleBar,
    OpenPage(OverlayMenuPage),
    ToggleOsd,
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

/// Shared label of the viewer sound toggle (NSH viewer panel).
pub fn viewer_sound_label(enabled: bool) -> &'static str {
    if enabled { "声音：开" } else { "声音：关" }
}

/// Shared label of a viewer playback volume step (NSH viewer panel).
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
        OverlayHit::HostDisplayMode(mode) => Some(ViewerPrefsPatch::UnifiedResolution(mode)),
        OverlayHit::ToggleVsync => Some(ViewerPrefsPatch::Vsync(!prefs.vsync)),
        OverlayHit::ToggleImmersiveKeys => {
            Some(ViewerPrefsPatch::ImmersiveKeys(!prefs.immersive_keys))
        }
        OverlayHit::ToggleConstantFps => Some(ViewerPrefsPatch::ConstantFps(!prefs.constant_fps)),
        OverlayHit::ToggleOsd => Some(ViewerPrefsPatch::OsdEnabled(!prefs.osd_enabled)),
        OverlayHit::ToggleBar
        | OverlayHit::OpenPage(_)
        | OverlayHit::Display(_)
        | OverlayHit::SendCtrlAltDel
        | OverlayHit::DismissLagHint(_)
        | OverlayHit::ToggleFullscreen
        | OverlayHit::Disconnect => None,
    }
}

pub fn apply_overlay_hit(mut prefs: ViewerPrefs, hit: OverlayHit) -> OverlayAction {
    match hit {
        OverlayHit::ToggleBar => OverlayAction::ToggleBar,
        OverlayHit::OpenPage(page) => OverlayAction::OpenPage(page),
        OverlayHit::ToggleOsd => OverlayAction::ToggleOsd,
        OverlayHit::Codec(codec) => {
            prefs.codec = codec;
            OverlayAction::UpdatePrefs(prefs)
        }
        OverlayHit::ResolutionCap(cap) => {
            prefs.resolution_cap = cap;
            OverlayAction::UpdatePrefs(prefs)
        }
        OverlayHit::TargetFps(fps) => {
            ViewerPrefsPatch::TargetFps(fps).apply(&mut prefs);
            OverlayAction::UpdatePrefs(prefs)
        }
        OverlayHit::MaxBitrate(bitrate) => {
            ViewerPrefsPatch::MaxBitrate(bitrate).apply(&mut prefs);
            OverlayAction::UpdatePrefs(prefs)
        }
        OverlayHit::HostDisplayMode(mode) => {
            ViewerPrefsPatch::UnifiedResolution(mode).apply(&mut prefs);
            OverlayAction::UpdatePrefs(prefs)
        }
        OverlayHit::Display(id) => OverlayAction::SelectDisplay(id),
        OverlayHit::ToggleVsync => {
            prefs.vsync = !prefs.vsync;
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
        OverlayHit::SendCtrlAltDel => OverlayAction::SendCtrlAltDel,
        OverlayHit::DismissLagHint(_) => OverlayAction::UpdatePrefs(prefs),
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
    /// Disabled (greyed-out, non-clickable) option such as an unsupported codec.
    Disabled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ButtonKind {
    /// Circular `34×34` Mio floating orb.
    Orb,
    /// Sub-page header back button (`‹ 返回`).
    Back,
    /// Full-width menu row (left primary label + optional right secondary value / chevron).
    MenuRow { chevron: bool },
    /// Two-line vertical display row (name + resolution/refresh subtitle + right checkmark).
    DisplayRow,
    /// Full-width menu row with an iOS-style pill toggle switch on the right.
    SwitchRow { checked: bool },
    /// Item inside a segmented control track.
    Segment,
    /// Bitrate chip button.
    Chip,
    /// Centered red danger action row (`断开连接`).
    DangerRow,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OverlayButton {
    pub hit: OverlayHit,
    pub rect: PixelRect,
    pub label: String,
    pub secondary: Option<String>,
    pub tone: ButtonTone,
    pub kind: ButtonKind,
    pub disabled: bool,
    pub checked: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LabelStyle {
    HeaderTitle,
    HeaderMeta,
    SectionTitle,
    Notice,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OverlayLabel {
    pub rect: PixelRect,
    pub text: String,
    pub style: LabelStyle,
}

/// Independent click-through performance OSD strip layout in viewer client coordinates.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OsdLayout {
    pub corner: OsdCorner,
    pub rect: PixelRect,
    pub text: String,
    pub codec_label: String,
    pub route: Option<MemberPathKind>,
}

impl OsdLayout {
    /// Builds the single-line performance OSD layout when `state.show_osd()` is enabled.
    /// Returns `None` when OSD is disabled or the viewer window is hidden/minimized.
    pub fn build(
        state: &OverlayState,
        client_w: i32,
        client_h: i32,
        dpi: u32,
        status: &ViewerStatus,
        fallback_codec: Codec,
    ) -> Option<Self> {
        if !state.show_osd() || client_w <= 0 || client_h <= 0 {
            return None;
        }
        let margin = scale_px(OSD_MARGIN_LOGICAL, dpi);
        let height = scale_px(OSD_HEIGHT_LOGICAL, dpi).min(client_h.max(1));
        let text = format_osd_strip(status, fallback_codec);
        let codec_label = status.codec.unwrap_or(fallback_codec).label().to_owned();
        let estimated_logical_w = estimate_osd_logical_width(&text);
        let max_w = (client_w - margin * 2).max(1);
        let width = scale_px(estimated_logical_w, dpi).min(max_w);
        let top = margin.min((client_h - height).max(0));
        let top_right_left = (client_w - margin - width).max(0);
        let top_right_rect = PixelRect::new(
            top_right_left,
            top,
            top_right_left + width,
            top + height,
        );
        let corner = state.osd_corner_for_rect(client_w, client_h, dpi, top_right_rect);
        let left = match corner {
            OsdCorner::TopRight => top_right_left,
            OsdCorner::TopLeft => margin.min((client_w - width).max(0)),
        };
        Some(Self {
            corner,
            rect: PixelRect::new(left, top, left + width, top + height),
            text,
            codec_label,
            route: status.route,
        })
    }
}

fn estimate_osd_logical_width(text: &str) -> i32 {
    let body = text.strip_prefix("● ").unwrap_or(text);
    let mut width_tenths: i32 = 280; // left dot + horizontal padding (28 logical px)
    for ch in body.chars() {
        if ch.is_ascii() {
            width_tenths += 68;
        } else {
            width_tenths += 116;
        }
    }
    ((width_tenths + 9) / 10).max(120)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OverlayLayout {
    pub display: OverlayDisplay,
    pub menu_page: OverlayMenuPage,
    pub offset_x: i32,
    pub offset_y: i32,
    pub width: i32,
    pub height: i32,
    /// Floating orb rectangle in overlay-local coordinates.
    pub orb_rect: PixelRect,
    /// Dropdown menu panel rectangle in overlay-local coordinates (`Some` when `ExpandedBar`).
    pub menu_rect: Option<PixelRect>,
    /// Horizontal divider lines inside the dropdown menu (overlay-local coordinates).
    pub separators: Vec<PixelRect>,
    /// Background tracks behind segmented controls (overlay-local coordinates).
    pub segment_tracks: Vec<PixelRect>,
    /// Optional status dot in the root menu header: `(cx, cy, route)` in overlay-local coordinates.
    pub header_dot: Option<(i32, i32, Option<MemberPathKind>)>,
    pub buttons: Vec<OverlayButton>,
    pub labels: Vec<OverlayLabel>,
    /// Independent click-through OSD layout in viewer client coordinates (never hit-tested).
    pub osd: Option<OsdLayout>,
    /// Currently active, non-dismissed 4-5 char lag attribution hint, if any.
    pub lag_hint: Option<LagHint>,
    pub telemetry_rect: Option<PixelRect>,
    pub telemetry_text: String,
}

impl OverlayLayout {
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        state: &OverlayState,
        client_w: i32,
        client_h: i32,
        dpi: u32,
        prefs: ViewerPrefs,
        status: &ViewerStatus,
        host_name: &str,
        active_display_id: Option<u32>,
    ) -> Option<Self> {
        let display = state.display();
        if display == OverlayDisplay::Hidden || client_w <= 0 || client_h <= 0 {
            return None;
        }
        let scale = |logical: i32| scale_px(logical, dpi);
        let margin = scale(ORB_MARGIN_LOGICAL);
        let client_orb = state.resolved_orb_rect(client_w, client_h, dpi);
        let osd = OsdLayout::build(state, client_w, client_h, dpi, status, prefs.codec);
        let lag_hint = state.active_lag_hint();
        let telemetry_text = format_overlay_telemetry(status, prefs.codec);

        match display {
            OverlayDisplay::Hidden => None,
            OverlayDisplay::FloatingPill => {
                let orb_local = PixelRect::new(0, 0, client_orb.width(), client_orb.height());
                Some(Self {
                    display,
                    menu_page: OverlayMenuPage::Root,
                    offset_x: client_orb.left,
                    offset_y: client_orb.top,
                    width: client_orb.width(),
                    height: client_orb.height(),
                    orb_rect: orb_local,
                    menu_rect: None,
                    separators: Vec::new(),
                    segment_tracks: Vec::new(),
                    header_dot: None,
                    buttons: vec![OverlayButton {
                        hit: OverlayHit::ToggleBar,
                        rect: orb_local,
                        label: String::new(),
                        secondary: None,
                        tone: ButtonTone::Pill,
                        kind: ButtonKind::Orb,
                        disabled: false,
                        checked: false,
                    }],
                    labels: Vec::new(),
                    osd,
                    lag_hint,
                    telemetry_rect: None,
                    telemetry_text,
                })
            }
            OverlayDisplay::ExpandedBar => {
                let displays = &status.displays.displays;
                let effective_page =
                    if state.menu_page == OverlayMenuPage::Displays && displays.len() <= 1 {
                        OverlayMenuPage::Root
                    } else {
                        state.menu_page
                    };
                let gap = scale(MENU_GAP_LOGICAL);
                let max_menu_w = (client_w - margin * 2).max(scale(160).min(client_w));
                let menu_w = scale(MENU_WIDTH_LOGICAL).min(max_menu_w);

                // Place the dropdown menu directly below the orb when in the upper half,
                // or above the orb when docked in the lower half of the window.
                let orb_center_y = (client_orb.top + client_orb.bottom) / 2;
                let place_below = orb_center_y <= client_h / 2;
                let avail_menu_h = if place_below {
                    (client_h - margin - (client_orb.bottom + gap)).max(scale(120).min(client_h))
                } else {
                    (client_orb.top - gap - margin).max(scale(120).min(client_h))
                };

                let build_menu = |compact: bool| {
                    build_menu_contents(
                        effective_page,
                        menu_w,
                        dpi,
                        prefs,
                        state.fullscreen,
                        state.osd_enabled,
                        lag_hint,
                        status,
                        host_name,
                        active_display_id,
                        compact,
                    )
                };

                let mut built = build_menu(false);
                if built.height > avail_menu_h {
                    built = build_menu(true);
                }

                // Proportional safeguard for ultra-short viewports so every control
                // remains strictly inside `[0..menu_h]` and clickable.
                let menu_h = if built.height > avail_menu_h {
                    let ratio = avail_menu_h as f64 / built.height.max(1) as f64;
                    let rescale_rect = |rect: &mut PixelRect| {
                        let top = ((rect.top as f64 * ratio).floor() as i32)
                            .clamp(0, (avail_menu_h - 1).max(0));
                        let bottom = ((rect.bottom as f64 * ratio).floor() as i32)
                            .max(top + 1)
                            .min(avail_menu_h);
                        rect.top = top;
                        rect.bottom = bottom;
                    };
                    for button in &mut built.buttons {
                        rescale_rect(&mut button.rect);
                    }
                    for label in &mut built.labels {
                        rescale_rect(&mut label.rect);
                    }
                    for sep in &mut built.separators {
                        rescale_rect(sep);
                    }
                    for track in &mut built.segment_tracks {
                        rescale_rect(track);
                    }
                    if let Some((_, cy, _)) = built.header_dot.as_mut() {
                        *cy = ((*cy as f64 * ratio).round() as i32)
                            .clamp(1, (avail_menu_h - 1).max(1));
                    }
                    avail_menu_h
                } else {
                    built.height
                };

                let orb_center_x = (client_orb.left + client_orb.right) / 2;
                let min_menu_x = margin.min((client_w - menu_w).max(0));
                let max_menu_x = (client_w - margin - menu_w).max(min_menu_x);
                let menu_client_x = if orb_center_x <= client_w / 2 {
                    client_orb.left
                } else {
                    client_orb.right - menu_w
                }
                .clamp(min_menu_x, max_menu_x);
                let menu_client_y = if place_below {
                    (client_orb.bottom + gap).min((client_h - menu_h).max(0))
                } else {
                    (client_orb.top - gap - menu_h).max(0)
                };
                let client_menu = PixelRect::new(
                    menu_client_x,
                    menu_client_y,
                    menu_client_x + menu_w,
                    menu_client_y + menu_h,
                );

                // Tight popup bounding box covering both the orb and the dropdown menu.
                let offset_x = client_orb.left.min(client_menu.left);
                let offset_y = client_orb.top.min(client_menu.top);
                let right = client_orb.right.max(client_menu.right);
                let bottom = client_orb.bottom.max(client_menu.bottom);
                let width = right - offset_x;
                let height = bottom - offset_y;

                let orb_local = client_orb.translated(-offset_x, -offset_y);
                let menu_local = client_menu.translated(-offset_x, -offset_y);
                let menu_dx = menu_local.left;
                let menu_dy = menu_local.top;

                let mut buttons = Vec::with_capacity(built.buttons.len() + 1);
                buttons.push(OverlayButton {
                    hit: OverlayHit::ToggleBar,
                    rect: orb_local,
                    label: String::new(),
                    secondary: None,
                    tone: ButtonTone::Selected,
                    kind: ButtonKind::Orb,
                    disabled: false,
                    checked: true,
                });
                for mut button in built.buttons {
                    button.rect = button.rect.translated(menu_dx, menu_dy);
                    buttons.push(button);
                }

                let labels = built
                    .labels
                    .into_iter()
                    .map(|mut l| {
                        l.rect = l.rect.translated(menu_dx, menu_dy);
                        l
                    })
                    .collect();
                let separators = built
                    .separators
                    .into_iter()
                    .map(|r| r.translated(menu_dx, menu_dy))
                    .collect();
                let segment_tracks = built
                    .segment_tracks
                    .into_iter()
                    .map(|r| r.translated(menu_dx, menu_dy))
                    .collect();
                let header_dot = built
                    .header_dot
                    .map(|(cx, cy, route)| (cx + menu_dx, cy + menu_dy, route));

                Some(Self {
                    display,
                    menu_page: effective_page,
                    offset_x,
                    offset_y,
                    width,
                    height,
                    orb_rect: orb_local,
                    menu_rect: Some(menu_local),
                    separators,
                    segment_tracks,
                    header_dot,
                    buttons,
                    labels,
                    osd,
                    lag_hint,
                    telemetry_rect: None,
                    telemetry_text,
                })
            }
        }
    }

    /// Hit-tests interactive controls in overlay-local coordinates.
    /// Disabled controls (such as unsupported codecs) are never clickable.
    pub fn hit_test(&self, x: i32, y: i32) -> Option<OverlayHit> {
        self.buttons
            .iter()
            .find(|button| !button.disabled && button.rect.contains(x, y))
            .map(|button| button.hit)
    }

    /// Hit-tests interactive controls in viewer client coordinates.
    /// The click-through performance OSD region ALWAYS returns `None`.
    pub fn hit_test_client(&self, client_x: i32, client_y: i32) -> Option<OverlayHit> {
        if let Some(osd) = &self.osd
            && osd.rect.contains(client_x, client_y)
        {
            return None;
        }
        self.hit_test(client_x - self.offset_x, client_y - self.offset_y)
    }
}

struct BuiltMenu {
    height: i32,
    buttons: Vec<OverlayButton>,
    labels: Vec<OverlayLabel>,
    separators: Vec<PixelRect>,
    segment_tracks: Vec<PixelRect>,
    header_dot: Option<(i32, i32, Option<MemberPathKind>)>,
}

#[allow(clippy::too_many_arguments)]
fn build_menu_contents(
    page: OverlayMenuPage,
    menu_w: i32,
    dpi: u32,
    prefs: ViewerPrefs,
    fullscreen: bool,
    osd_enabled: bool,
    lag_hint: Option<LagHint>,
    status: &ViewerStatus,
    host_name: &str,
    active_display_id: Option<u32>,
    compact: bool,
) -> BuiltMenu {
    let scale = |logical: i32| scale_px(logical, dpi);
    let head_h = scale(if compact { 32 } else { 38 });
    let pad_x = scale(6);
    let pad_y = scale(if compact { 4 } else { 6 });
    let row_h = scale(if compact { 26 } else { 32 });
    let row_gap = scale(2);
    let inner_left = pad_x;
    let inner_right = (menu_w - pad_x).max(inner_left + 1);

    let mut buttons = Vec::new();
    let mut labels = Vec::new();
    let mut separators = Vec::new();
    let mut segment_tracks = Vec::new();
    let mut header_dot = None;

    // Header separator at bottom of the 38px header bar.
    separators.push(PixelRect::new(0, head_h - 1, menu_w, head_h));

    let mut y = head_h + pad_y;
    let normalized_prefs = prefs.normalized();
    let active_codec = status.codec.unwrap_or(normalized_prefs.codec);

    match page {
        OverlayMenuPage::Root => {
            let dot_x = scale(15);
            let dot_y = head_h / 2;
            header_dot = Some((dot_x, dot_y, status.route));

            let meta_text = format_menu_header_meta(status);
            let meta_w = scale(96).min((menu_w / 2).max(scale(60)));
            let title_left = scale(25);
            let title_right = (menu_w - scale(12) - meta_w - scale(6)).max(title_left + 1);
            let display_host = if host_name.trim().is_empty() {
                "MioCube"
            } else {
                host_name.trim()
            };
            labels.push(OverlayLabel {
                rect: PixelRect::new(title_left, 0, title_right, head_h),
                text: display_host.to_owned(),
                style: LabelStyle::HeaderTitle,
            });
            labels.push(OverlayLabel {
                rect: PixelRect::new(menu_w - scale(12) - meta_w, 0, menu_w - scale(12), head_h),
                text: meta_text,
                style: LabelStyle::HeaderMeta,
            });

            if let Some(hint) = lag_hint {
                let hint_h = scale(if compact { 22 } else { 26 });
                let hint_track = PixelRect::new(inner_left, y, inner_right, y + hint_h);
                segment_tracks.push(hint_track);

                let dismiss_w = scale(if compact { 20 } else { 22 });
                let dismiss_pad = scale(2);
                let dismiss_left =
                    (hint_track.right - dismiss_pad - dismiss_w).max(hint_track.left + 1);
                let dismiss_rect = PixelRect::new(
                    dismiss_left,
                    hint_track.top + dismiss_pad,
                    (hint_track.right - dismiss_pad).max(dismiss_left + 1),
                    (hint_track.bottom - dismiss_pad).max(hint_track.top + dismiss_pad + 1),
                );
                let text_left = hint_track.left + scale(8);
                let text_right = (dismiss_left - scale(4)).max(text_left + 1);
                labels.push(OverlayLabel {
                    rect: PixelRect::new(text_left, hint_track.top, text_right, hint_track.bottom),
                    text: hint.label(),
                    style: LabelStyle::Notice,
                });
                buttons.push(OverlayButton {
                    hit: OverlayHit::DismissLagHint(hint.reason),
                    rect: dismiss_rect,
                    label: "×".to_owned(),
                    secondary: None,
                    tone: ButtonTone::Normal,
                    kind: ButtonKind::Chip,
                    disabled: false,
                    checked: false,
                });
                y += hint_h + scale(4);
            }

            // 1) Displays entry — strictly only shown when multiple displays exist.
            let displays = &status.displays.displays;
            if displays.len() > 1 {
                let active_label = active_display_short_label(displays, active_display_id);
                let secondary = format!("{active_label} / {}", displays.len());
                buttons.push(OverlayButton {
                    hit: OverlayHit::OpenPage(OverlayMenuPage::Displays),
                    rect: PixelRect::new(inner_left, y, inner_right, y + row_h),
                    label: "显示器".to_owned(),
                    secondary: Some(secondary),
                    tone: ButtonTone::Normal,
                    kind: ButtonKind::MenuRow { chevron: true },
                    disabled: false,
                    checked: false,
                });
                y += row_h + row_gap;
            }

            // 2) Quality & Codec entry
            let quality_summary = format!(
                "{} · {} · {}",
                active_codec.label(),
                normalized_prefs.target_fps.as_u16(),
                bitrate_short_label(normalized_prefs.max_bitrate),
            );
            buttons.push(OverlayButton {
                hit: OverlayHit::OpenPage(OverlayMenuPage::Quality),
                rect: PixelRect::new(inner_left, y, inner_right, y + row_h),
                label: "画质与编码".to_owned(),
                secondary: Some(quality_summary),
                tone: ButtonTone::Normal,
                kind: ButtonKind::MenuRow { chevron: true },
                disabled: false,
                checked: false,
            });
            y += row_h + row_gap;

            // 3) Performance OSD toggle switch
            buttons.push(OverlayButton {
                hit: OverlayHit::ToggleOsd,
                rect: PixelRect::new(inner_left, y, inner_right, y + row_h),
                label: "性能 OSD".to_owned(),
                secondary: None,
                tone: ButtonTone::Normal,
                kind: ButtonKind::SwitchRow {
                    checked: osd_enabled,
                },
                disabled: false,
                checked: osd_enabled,
            });
            y += row_h + scale(4);

            // Separator
            separators.push(PixelRect::new(
                scale(12),
                y,
                (menu_w - scale(12)).max(scale(13)),
                y + 1,
            ));
            y += scale(5);

            // 4) Immersive hotkeys toggle switch
            buttons.push(OverlayButton {
                hit: OverlayHit::ToggleImmersiveKeys,
                rect: PixelRect::new(inner_left, y, inner_right, y + row_h),
                label: "沉浸热键".to_owned(),
                secondary: None,
                tone: ButtonTone::Normal,
                kind: ButtonKind::SwitchRow {
                    checked: prefs.immersive_keys,
                },
                disabled: false,
                checked: prefs.immersive_keys,
            });
            y += row_h + row_gap;

            // 5) Borderless fullscreen (F11)
            buttons.push(OverlayButton {
                hit: OverlayHit::ToggleFullscreen,
                rect: PixelRect::new(inner_left, y, inner_right, y + row_h),
                label: if fullscreen {
                    "退出全屏".to_owned()
                } else {
                    "无边框全屏".to_owned()
                },
                secondary: Some("F11".to_owned()),
                tone: ButtonTone::Normal,
                kind: ButtonKind::MenuRow { chevron: false },
                disabled: false,
                checked: fullscreen,
            });
            y += row_h + row_gap;

            // 6) Send Ctrl+Alt+Del
            let cad_feedback = status.ctrl_alt_del_feedback.as_ref().and_then(|fb| {
                (fb.at.elapsed() < std::time::Duration::from_secs(8)).then_some(match fb.outcome {
                    CtrlAltDelOutcome::Sent => "已发送".to_owned(),
                    CtrlAltDelOutcome::PolicyBlocked => "策略阻止".to_owned(),
                    CtrlAltDelOutcome::Unavailable => "不支持".to_owned(),
                })
            });
            buttons.push(OverlayButton {
                hit: OverlayHit::SendCtrlAltDel,
                rect: PixelRect::new(inner_left, y, inner_right, y + row_h),
                label: "发送 Ctrl+Alt+Del".to_owned(),
                secondary: cad_feedback,
                tone: ButtonTone::Normal,
                kind: ButtonKind::MenuRow { chevron: false },
                disabled: false,
                checked: false,
            });
            y += row_h + scale(4);

            // Separator
            separators.push(PixelRect::new(
                scale(12),
                y,
                (menu_w - scale(12)).max(scale(13)),
                y + 1,
            ));
            y += scale(5);

            // 7) Disconnect (danger red)
            buttons.push(OverlayButton {
                hit: OverlayHit::Disconnect,
                rect: PixelRect::new(inner_left, y, inner_right, y + row_h),
                label: "断开连接".to_owned(),
                secondary: None,
                tone: ButtonTone::Danger,
                kind: ButtonKind::DangerRow,
                disabled: false,
                checked: false,
            });
            y += row_h;
        }
        OverlayMenuPage::Displays => {
            let back_w = scale(52);
            buttons.push(OverlayButton {
                hit: OverlayHit::OpenPage(OverlayMenuPage::Root),
                rect: PixelRect::new(scale(6), scale(4), scale(6) + back_w, head_h - scale(4)),
                label: "返回".to_owned(),
                secondary: None,
                tone: ButtonTone::Normal,
                kind: ButtonKind::Back,
                disabled: false,
                checked: false,
            });
            let meta_w = scale(74);
            labels.push(OverlayLabel {
                rect: PixelRect::new(
                    scale(6) + back_w + scale(4),
                    0,
                    (menu_w - scale(10) - meta_w).max(scale(6) + back_w + scale(8)),
                    head_h,
                ),
                text: "切换显示器".to_owned(),
                style: LabelStyle::HeaderTitle,
            });
            labels.push(OverlayLabel {
                rect: PixelRect::new(menu_w - scale(10) - meta_w, 0, menu_w - scale(10), head_h),
                text: "Ctrl+Shift+D".to_owned(),
                style: LabelStyle::HeaderMeta,
            });

            let disp_row_h = scale(if compact { 34 } else { 42 });
            for display in &status.displays.displays {
                let checked = active_display_id == Some(display.id);
                let title = format_display_row_title(display);
                let subtitle = format_display_row_meta(display);
                buttons.push(OverlayButton {
                    hit: OverlayHit::Display(display.id),
                    rect: PixelRect::new(inner_left, y, inner_right, y + disp_row_h),
                    label: title,
                    secondary: Some(subtitle),
                    tone: if checked {
                        ButtonTone::Selected
                    } else {
                        ButtonTone::Normal
                    },
                    kind: ButtonKind::DisplayRow,
                    disabled: false,
                    checked,
                });
                y += disp_row_h + row_gap;
            }
            if !status.displays.displays.is_empty() {
                y -= row_gap;
            }
        }
        OverlayMenuPage::Quality => {
            let back_w = scale(52);
            buttons.push(OverlayButton {
                hit: OverlayHit::OpenPage(OverlayMenuPage::Root),
                rect: PixelRect::new(scale(6), scale(4), scale(6) + back_w, head_h - scale(4)),
                label: "返回".to_owned(),
                secondary: None,
                tone: ButtonTone::Normal,
                kind: ButtonKind::Back,
                disabled: false,
                checked: false,
            });
            labels.push(OverlayLabel {
                rect: PixelRect::new(
                    scale(6) + back_w + scale(6),
                    0,
                    menu_w - scale(12),
                    head_h,
                ),
                text: "画质与编码".to_owned(),
                style: LabelStyle::HeaderTitle,
            });

            let sec_h = scale(if compact { 15 } else { 18 });
            let sec_gap = scale(if compact { 3 } else { 5 });
            let seg_h = scale(if compact { 24 } else { 30 });
            let seg_pad = scale(2);
            let seg_gap = scale(2);
            let seg_left = scale(12);
            let seg_right = (menu_w - scale(12)).max(seg_left + 1);

            let add_section =
                |labels: &mut Vec<OverlayLabel>, title: &str, cursor_y: &mut i32| {
                    labels.push(OverlayLabel {
                        rect: PixelRect::new(
                            scale(14),
                            *cursor_y,
                            menu_w - scale(12),
                            *cursor_y + sec_h,
                        ),
                        text: title.to_owned(),
                        style: LabelStyle::SectionTitle,
                    });
                    *cursor_y += sec_h + scale(2);
                };

            let mut add_segmented = |buttons: &mut Vec<OverlayButton>,
                                     items: &[(OverlayHit, &str, bool, bool)],
                                     cursor_y: &mut i32,
                                     gap_after: i32| {
                let track = PixelRect::new(seg_left, *cursor_y, seg_right, *cursor_y + seg_h);
                segment_tracks.push(track);
                let count = items.len().max(1) as i32;
                let usable_w = (track.width() - seg_pad * 2 - seg_gap * (count - 1)).max(count);
                let mut x = track.left + seg_pad;
                for (idx, &(hit, label, selected, disabled)) in items.iter().enumerate() {
                    let w = if idx + 1 == items.len() {
                        (track.right - seg_pad - x).max(1)
                    } else {
                        (usable_w / count).max(1)
                    };
                    let tone = if disabled {
                        ButtonTone::Disabled
                    } else if selected {
                        ButtonTone::Selected
                    } else {
                        ButtonTone::Normal
                    };
                    buttons.push(OverlayButton {
                        hit,
                        rect: PixelRect::new(
                            x,
                            track.top + seg_pad,
                            x + w,
                            track.bottom - seg_pad,
                        ),
                        label: label.to_owned(),
                        secondary: None,
                        tone,
                        kind: ButtonKind::Segment,
                        disabled,
                        checked: selected && !disabled,
                    });
                    x += w + seg_gap;
                }
                *cursor_y += seg_h + gap_after;
            };

            let normalized_prefs = prefs.normalized();

            // 1) Video Codec (AV1 | HEVC | H.264) with `supported_codecs` disablement
            add_section(&mut labels, "视频编码", &mut y);
            let supported = &status.supported_codecs;
            let codec_items = [
                (
                    OverlayHit::Codec(Codec::Av1),
                    "AV1",
                    active_codec == Codec::Av1,
                    !is_codec_supported(Codec::Av1, supported),
                ),
                (
                    OverlayHit::Codec(Codec::Hevc),
                    "HEVC",
                    active_codec == Codec::Hevc,
                    !is_codec_supported(Codec::Hevc, supported),
                ),
                (
                    OverlayHit::Codec(Codec::H264),
                    "H.264",
                    active_codec == Codec::H264,
                    !is_codec_supported(Codec::H264, supported),
                ),
            ];
            add_segmented(&mut buttons, &codec_items, &mut y, sec_gap);

            // 2) Unified Resolution (Row 1: 保持主机 | 匹配本机; Row 2: 2K | 1080p | 720p)
            add_section(&mut labels, "分辨率", &mut y);
            add_segmented(
                &mut buttons,
                &[
                    (
                        OverlayHit::HostDisplayMode(HostDisplayMode::KeepHost),
                        "保持主机",
                        prefs.host_display_mode == HostDisplayMode::KeepHost,
                        false,
                    ),
                    (
                        OverlayHit::HostDisplayMode(HostDisplayMode::UseClient),
                        "匹配本机",
                        prefs.host_display_mode == HostDisplayMode::UseClient,
                        false,
                    ),
                ],
                &mut y,
                scale(3),
            );
            let mode_notice = status
                .displays
                .mode_notice
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            add_segmented(
                &mut buttons,
                &[
                    (
                        OverlayHit::HostDisplayMode(HostDisplayMode::P1440),
                        "2K",
                        prefs.host_display_mode == HostDisplayMode::P1440,
                        false,
                    ),
                    (
                        OverlayHit::HostDisplayMode(HostDisplayMode::P1080),
                        "1080p",
                        prefs.host_display_mode == HostDisplayMode::P1080,
                        false,
                    ),
                    (
                        OverlayHit::HostDisplayMode(HostDisplayMode::P720),
                        "720p",
                        prefs.host_display_mode == HostDisplayMode::P720,
                        false,
                    ),
                ],
                &mut y,
                if mode_notice.is_some() {
                    scale(2)
                } else {
                    sec_gap
                },
            );
            if let Some(notice) = mode_notice {
                let notice_h = scale(if compact { 14 } else { 16 });
                labels.push(OverlayLabel {
                    rect: PixelRect::new(scale(14), y, menu_w - scale(12), y + notice_h),
                    text: notice.to_owned(),
                    style: LabelStyle::Notice,
                });
                y += notice_h + sec_gap;
            }

            // 3) Target FPS: 3 slots by default (30/60/120), or 4 slots when custom_max_fps is configured
            add_section(&mut labels, "目标帧率", &mut y);
            if let Some(custom_fps) = normalized_prefs.custom_max_fps {
                let custom_label = custom_fps.to_string();
                add_segmented(
                    &mut buttons,
                    &[
                        (
                            OverlayHit::TargetFps(TargetFps::Fps30),
                            "30",
                            normalized_prefs.target_fps == TargetFps::Fps30,
                            false,
                        ),
                        (
                            OverlayHit::TargetFps(TargetFps::Fps60),
                            "60",
                            normalized_prefs.target_fps == TargetFps::Fps60,
                            false,
                        ),
                        (
                            OverlayHit::TargetFps(TargetFps::Fps120),
                            "120",
                            normalized_prefs.target_fps == TargetFps::Fps120,
                            false,
                        ),
                        (
                            OverlayHit::TargetFps(TargetFps::Custom(custom_fps)),
                            custom_label.as_str(),
                            normalized_prefs.target_fps == TargetFps::Custom(custom_fps),
                            false,
                        ),
                    ],
                    &mut y,
                    sec_gap,
                );
            } else {
                add_segmented(
                    &mut buttons,
                    &[
                        (
                            OverlayHit::TargetFps(TargetFps::Fps30),
                            "30 FPS",
                            normalized_prefs.target_fps == TargetFps::Fps30,
                            false,
                        ),
                        (
                            OverlayHit::TargetFps(TargetFps::Fps60),
                            "60 FPS",
                            normalized_prefs.target_fps == TargetFps::Fps60,
                            false,
                        ),
                        (
                            OverlayHit::TargetFps(TargetFps::Fps120),
                            "120 FPS",
                            normalized_prefs.target_fps == TargetFps::Fps120,
                            false,
                        ),
                    ],
                    &mut y,
                    sec_gap,
                );
            }

            // 4) Max Bitrate chips (2 tidy rows: 自动/3M/5M/10M + 20M/30M/50M[/{custom}M])
            add_section(&mut labels, "码率上限", &mut y);
            let chip_h = scale(if compact { 21 } else { 25 });
            let chip_gap = scale(4);
            let row1 = [
                (MaxBitrate::Auto, std::borrow::Cow::Borrowed("自动")),
                (MaxBitrate::Mbps3, std::borrow::Cow::Borrowed("3M")),
                (MaxBitrate::Mbps5, std::borrow::Cow::Borrowed("5M")),
                (MaxBitrate::Mbps10, std::borrow::Cow::Borrowed("10M")),
            ];
            let mut row2 = vec![
                (MaxBitrate::Mbps20, std::borrow::Cow::Borrowed("20M")),
                (MaxBitrate::Mbps30, std::borrow::Cow::Borrowed("30M")),
                (MaxBitrate::Mbps50, std::borrow::Cow::Borrowed("50M")),
            ];
            if let Some(mbps) = normalized_prefs.custom_max_bitrate_mbps {
                row2.push((
                    MaxBitrate::CustomMbps(mbps),
                    std::borrow::Cow::Owned(format!("{mbps}M")),
                ));
            }
            for row in [&row1[..], &row2[..]] {
                let cols = 4;
                let total_w = (seg_right - seg_left).max(cols);
                let cell_w = ((total_w - chip_gap * (cols - 1)) / cols).max(1);
                let mut cx = seg_left;
                for (idx, (bitrate, label)) in row.iter().enumerate() {
                    let w = if idx + 1 == 4 {
                        (seg_right - cx).max(1)
                    } else {
                        cell_w
                    };
                    let selected = normalized_prefs.max_bitrate == *bitrate;
                    buttons.push(OverlayButton {
                        hit: OverlayHit::MaxBitrate(*bitrate),
                        rect: PixelRect::new(cx, y, cx + w, y + chip_h),
                        label: label.as_ref().to_owned(),
                        secondary: None,
                        tone: if selected {
                            ButtonTone::Selected
                        } else {
                            ButtonTone::Normal
                        },
                        kind: ButtonKind::Chip,
                        disabled: false,
                        checked: selected,
                    });
                    cx += w + chip_gap;
                }
                y += chip_h + chip_gap;
            }
            y += scale(1);

            // Separator
            separators.push(PixelRect::new(
                scale(12),
                y,
                (menu_w - scale(12)).max(scale(13)),
                y + 1,
            ));
            y += scale(5);

            // 5) VSync switch
            buttons.push(OverlayButton {
                hit: OverlayHit::ToggleVsync,
                rect: PixelRect::new(inner_left, y, inner_right, y + row_h),
                label: "垂直同步 (VSync)".to_owned(),
                secondary: None,
                tone: ButtonTone::Normal,
                kind: ButtonKind::SwitchRow {
                    checked: prefs.vsync,
                },
                disabled: false,
                checked: prefs.vsync,
            });
            y += row_h + row_gap;

            // 7) Constant FPS (CFR) switch
            buttons.push(OverlayButton {
                hit: OverlayHit::ToggleConstantFps,
                rect: PixelRect::new(inner_left, y, inner_right, y + row_h),
                label: "恒定帧率 (CFR)".to_owned(),
                secondary: None,
                tone: ButtonTone::Normal,
                kind: ButtonKind::SwitchRow {
                    checked: prefs.constant_fps,
                },
                disabled: false,
                checked: prefs.constant_fps,
            });
            y += row_h;
        }
    }

    BuiltMenu {
        height: y + pad_y,
        buttons,
        labels,
        separators,
        segment_tracks,
        header_dot,
    }
}

fn bitrate_short_label(bitrate: MaxBitrate) -> std::borrow::Cow<'static, str> {
    match bitrate {
        MaxBitrate::Auto => std::borrow::Cow::Borrowed("自动"),
        MaxBitrate::Mbps3 => std::borrow::Cow::Borrowed("3M"),
        MaxBitrate::Mbps5 => std::borrow::Cow::Borrowed("5M"),
        MaxBitrate::Mbps10 => std::borrow::Cow::Borrowed("10M"),
        MaxBitrate::Mbps20 => std::borrow::Cow::Borrowed("20M"),
        MaxBitrate::Mbps30 => std::borrow::Cow::Borrowed("30M"),
        MaxBitrate::Mbps50 => std::borrow::Cow::Borrowed("50M"),
        MaxBitrate::CustomMbps(mbps) => std::borrow::Cow::Owned(format!("{mbps}M")),
    }
}

fn active_display_short_label(
    displays: &[DisplayDescriptor],
    active_display_id: Option<u32>,
) -> String {
    let active = active_display_id
        .and_then(|id| displays.iter().find(|d| d.id == id))
        .or_else(|| displays.iter().find(|d| d.primary))
        .or_else(|| displays.first());
    match active {
        Some(display) if !display.name.trim().is_empty() => display.name.trim().to_owned(),
        Some(display) => format!("显示器 {}", display.id),
        None => "显示器 1".to_owned(),
    }
}

fn format_display_row_title(display: &DisplayDescriptor) -> String {
    let base = if display.name.trim().is_empty() {
        format!("显示器 {}", display.id)
    } else {
        display.name.trim().to_owned()
    };
    if display.primary && !base.contains("主屏") {
        format!("{base}（主屏）")
    } else {
        base
    }
}

fn format_display_row_meta(display: &DisplayDescriptor) -> String {
    if display.refresh_hz > 0 {
        format!("{}×{} · {}Hz", display.width, display.height, display.refresh_hz)
    } else {
        format!("{}×{}", display.width, display.height)
    }
}

fn format_route_label(status: &ViewerStatus) -> &'static str {
    match status.route {
        Some(MemberPathKind::Direct) => "直连",
        Some(MemberPathKind::Relay) => "中继",
        None => match status.phase {
            ViewerPhase::Connecting | ViewerPhase::WaitingForKeyframe => "连接中",
            ViewerPhase::Switching => "切换中",
            ViewerPhase::Reconnecting => "重连中",
            ViewerPhase::Live => "路径未知",
            ViewerPhase::Closed => "已关闭",
        },
    }
}

/// Formats the root menu header right-side metadata: `<RTT>ms · 直连/中继`.
pub fn format_menu_header_meta(status: &ViewerStatus) -> String {
    let rtt = match status.rtt_ms {
        Some(ms) => format!("{ms}ms"),
        None => "--ms".to_owned(),
    };
    let route = format_route_label(status);
    format!("{rtt} · {route}")
}

fn format_us_as_tenths_ms(us: u64) -> String {
    let tenths = us.saturating_add(50) / 100;
    format!("{}.{}", tenths / 10, tenths % 10)
}

/// Formats the independent single-line performance OSD strip:
/// - With encoded resolution + host encode telemetry:
///   `● <Codec> <w>×<h> <fps>fps · <Mbps>M · 编<enc>/解<dec>ms · RTT <ms>ms · 直连/中继`
/// - Without host encode telemetry:
///   `● <Codec> [<w>×<h> ]<fps>fps · <Mbps>M · 解<dec>ms · RTT <ms>ms · 直连/中继`
pub fn format_osd_strip(status: &ViewerStatus, fallback_codec: Codec) -> String {
    let codec = status.codec.unwrap_or(fallback_codec).label();
    let resolution = match (status.stream_width, status.stream_height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => format!(" {w}×{h}"),
        _ => String::new(),
    };
    let fps = format!("{}fps", status.fps);
    let bitrate = if status.kbps >= 1000 {
        format!("{:.1}M", status.kbps as f64 / 1000.0)
    } else if status.kbps > 0 {
        format!("{}k", status.kbps)
    } else {
        "--M".to_owned()
    };
    let decode_text = match (status.decode_present_us, status.decode_present_ms) {
        (Some(us), _) => format_us_as_tenths_ms(us),
        (None, Some(ms)) => ms.to_string(),
        (None, None) => "--".to_owned(),
    };
    let timing = match status.encode_us {
        Some(us) => format!("编{}/解{}ms", format_us_as_tenths_ms(us), decode_text),
        None => format!("解{decode_text}ms"),
    };
    let rtt = match status.rtt_ms {
        Some(ms) => format!("RTT {ms}ms"),
        None => "RTT --ms".to_owned(),
    };
    let route = format_route_label(status);
    format!("● {codec}{resolution} {fps} · {bitrate} · {timing} · {rtt} · {route}")
}

/// Formats compact live telemetry for diagnostics and status reporting:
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
    let route = format_route_label(status);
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
    use crate::desktop_stream::DisplayTopology;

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
        assert_eq!(
            source_crop_rect(1280, 720, 1920, 1080),
            PixelRect::new(0, 0, 1280, 720)
        );
    }

    #[test]
    fn desktop_stream_letterbox_preserves_aspect_ratio_and_centers() {
        assert_eq!(
            letterbox_rect(1920, 1080, 1920, 1080),
            PixelRect::new(0, 0, 1920, 1080)
        );
        assert_eq!(
            letterbox_rect(2560, 1080, 1920, 1080),
            PixelRect::new(320, 0, 2240, 1080)
        );
        assert_eq!(
            letterbox_rect(1280, 960, 1920, 1080),
            PixelRect::new(0, 120, 1280, 840)
        );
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
    fn desktop_stream_overlay_state_machine_supports_independent_flip_and_f11() {
        let mut state = OverlayState::new(false);
        assert_eq!(state.display(), OverlayDisplay::FloatingPill);
        assert!(!state.osd_enabled);
        assert!(!state.show_osd());
        assert!(!state.is_independent_flip_ready());

        // Click orb / Ctrl+Alt+~ expands dropdown menu on Root page
        state.toggle_expanded();
        assert_eq!(state.display(), OverlayDisplay::ExpandedBar);
        assert_eq!(state.menu_page, OverlayMenuPage::Root);
        state.set_menu_page(OverlayMenuPage::Quality);
        assert_eq!(state.menu_page, OverlayMenuPage::Quality);

        // Enabling hide_floating_button while expanded keeps menu visible until collapsed
        state.set_hide_floating_button(true);
        assert_eq!(state.display(), OverlayDisplay::ExpandedBar);

        // Entering F11 fullscreen collapses menu and resets sub-page -> Independent Flip ready
        state.set_fullscreen(true);
        assert_eq!(state.display(), OverlayDisplay::Hidden);
        assert_eq!(state.menu_page, OverlayMenuPage::Root);
        assert!(state.is_independent_flip_ready());

        // Enabling OSD breaks Independent Flip until turned off again
        state.toggle_osd();
        assert!(state.show_osd());
        assert!(!state.is_independent_flip_ready());
        state.toggle_osd();
        assert!(state.is_independent_flip_ready());

        // Ctrl+Alt+~ still summons the dropdown even in fullscreen with hide_floating_button ON
        state.toggle_expanded();
        assert_eq!(state.display(), OverlayDisplay::ExpandedBar);
        assert!(!state.is_independent_flip_ready());
        state.toggle_expanded();
        assert_eq!(state.display(), OverlayDisplay::Hidden);
        assert!(state.is_independent_flip_ready());

        // Minimizing hides both orb and OSD; restoring returns previous state
        state.set_fullscreen(false);
        state.set_hide_floating_button(false);
        state.set_osd_enabled(true);
        assert_eq!(state.display(), OverlayDisplay::FloatingPill);
        assert!(state.show_osd());
        state.set_owner_visibility(true, true);
        assert_eq!(state.display(), OverlayDisplay::Hidden);
        assert!(!state.show_osd());
        state.set_owner_visibility(true, false);
        assert_eq!(state.display(), OverlayDisplay::FloatingPill);
        assert!(state.show_osd());
    }

    #[test]
    fn floating_orb_drag_free_parking_clamping_and_persistence_round_trip() {
        // Movement <= 5px is treated as a click; > 5px initiates drag
        assert!(!OverlayState::is_drag_distance(0, 0));
        assert!(!OverlayState::is_drag_distance(5, 0));
        assert!(!OverlayState::is_drag_distance(3, 4));
        assert!(OverlayState::is_drag_distance(4, 4));
        assert!(OverlayState::is_drag_distance(6, 0));

        // Default position (`None, None`) is top-left safe margin `(12, 12)`
        let mut state = OverlayState::new(false);
        assert_eq!(state.orb_x_bps, None);
        assert_eq!(state.orb_y_bps, None);
        assert_eq!(
            state.resolved_orb_rect(1280, 720, 96),
            PixelRect::new(12, 12, 46, 46)
        );
        assert_eq!(
            state.orb_rect(1280, 720, 96),
            PixelRect::new(12, 12, 46, 46)
        );

        // Dragging to the middle of the viewport parks freely (NO edge snapping!)
        state.toggle_expanded();
        state.drag_orb_to(600, 300, 1280, 720, 96);
        assert!(state.orb_dragging);
        assert!(!state.expanded, "dragging collapses an open menu");
        assert_eq!(
            state.resolved_orb_rect(1280, 720, 96),
            PixelRect::new(600, 300, 634, 334)
        );

        // External persisted prefs must NOT overwrite orb position while actively dragging
        let stale_prefs = ViewerPrefs {
            osd_enabled: true,
            orb_x_bps: Some(0),
            orb_y_bps: Some(0),
            ..ViewerPrefs::default()
        };
        state.apply_persisted_prefs(&stale_prefs);
        assert!(state.osd_enabled);
        assert_eq!(
            state.resolved_orb_rect(1280, 720, 96),
            PixelRect::new(600, 300, 634, 334)
        );

        let patch = state.finish_orb_drag(1280, 720, 96);
        assert!(!state.orb_dragging);
        let ViewerPrefsPatch::OrbPosition { x_bps, y_bps } = patch else {
            panic!("expected OrbPosition patch, got {patch:?}");
        };
        assert_eq!(state.orb_x_bps, Some(x_bps));
        assert_eq!(state.orb_y_bps, Some(y_bps));
        assert_eq!(
            state.resolved_orb_rect(1280, 720, 96),
            PixelRect::new(600, 300, 634, 334)
        );

        // Persisting into ViewerPrefs and rebuilding OverlayState restores the exact free position
        let mut prefs = ViewerPrefs::default();
        patch.apply(&mut prefs);
        ViewerPrefsPatch::OsdEnabled(true).apply(&mut prefs);
        let restored = OverlayState::from_prefs(&prefs);
        assert!(restored.osd_enabled);
        assert_eq!(restored.orb_x_bps, Some(x_bps));
        assert_eq!(restored.orb_y_bps, Some(y_bps));
        assert_eq!(
            restored.resolved_orb_rect(1280, 720, 96),
            PixelRect::new(600, 300, 634, 334)
        );
        // Resizing the window keeps the orb proportionally centered and inside safe bounds
        let resized = restored.resolved_orb_rect(1920, 1080, 96);
        assert!(resized.left >= 12 && resized.right <= 1920 - 12);
        assert!(resized.top >= 12 && resized.bottom <= 1080 - 12);
        assert!(resized.left > 800 && resized.left < 1000);

        // Dragging outside window bounds clamps cleanly to safe margins on release
        state.drag_orb_to(-50, 9999, 1280, 720, 96);
        let during = state.resolved_orb_rect(1280, 720, 96);
        assert_eq!(during.left, 0);
        assert_eq!(during.bottom, 720);
        let clamped_patch = state.finish_orb_drag(1280, 720, 96);
        assert_eq!(
            clamped_patch,
            ViewerPrefsPatch::OrbPosition {
                x_bps: 0,
                y_bps: 10_000,
            }
        );
        let parked = state.resolved_orb_rect(1280, 720, 96);
        assert_eq!(parked, PixelRect::new(12, 720 - 12 - 34, 46, 720 - 12));
    }

    #[test]
    fn osd_is_click_through_independent_formats_encode_decode_and_dodges_top_right_orb() {
        let mut state = OverlayState::new(false);
        let status = ViewerStatus {
            phase: ViewerPhase::Live,
            codec: Some(Codec::Av1),
            fps: 60,
            kbps: 10_200,
            encode_us: Some(2_100),
            decode_present_us: Some(1_400),
            decode_present_ms: Some(2),
            route: Some(MemberPathKind::Direct),
            rtt_ms: Some(12),
            ..Default::default()
        };

        // Disabled by default
        assert!(OsdLayout::build(&state, 1280, 720, 96, &status, Codec::Av1).is_none());

        // ToggleOsd produces a persisted OsdEnabled patch
        assert_eq!(
            overlay_hit_patch(ViewerPrefs::default(), OverlayHit::ToggleOsd),
            Some(ViewerPrefsPatch::OsdEnabled(true))
        );

        // Ctrl+Alt+Shift+S toggles OSD and consumes autorepeat + key-up locally
        let mut local_osd_key = false;
        assert_eq!(
            handle_osd_hotkey(&mut local_osd_key, true, false, true, false, true),
            OsdHotkeyDecision::Forward
        );
        assert_eq!(
            handle_osd_hotkey(&mut local_osd_key, true, false, true, true, true),
            OsdHotkeyDecision::ToggleOsd
        );
        state.toggle_osd();
        assert_eq!(
            handle_osd_hotkey(&mut local_osd_key, true, true, true, true, true),
            OsdHotkeyDecision::Swallow
        );
        assert_eq!(
            handle_osd_hotkey(&mut local_osd_key, false, false, false, false, false),
            OsdHotkeyDecision::Swallow
        );
        assert_eq!(
            handle_osd_hotkey(&mut local_osd_key, false, false, false, false, false),
            OsdHotkeyDecision::Forward
        );

        // Enabled with default top-left orb -> TopRight corner, exact 1-decimal encode+decode format
        let osd_tr = OsdLayout::build(&state, 1280, 720, 96, &status, Codec::Av1).expect("osd");
        assert_eq!(osd_tr.corner, OsdCorner::TopRight);
        assert_eq!(
            osd_tr.text,
            "● AV1 60fps · 10.2M · 编2.1/解1.4ms · RTT 12ms · 直连"
        );
        assert!(osd_tr.rect.right <= 1280 - 12 && osd_tr.rect.top == 12);

        // Without encode_us -> decode_present_us 1-decimal format
        let decode_only = ViewerStatus {
            encode_us: None,
            ..status.clone()
        };
        assert_eq!(
            format_osd_strip(&decode_only, Codec::Av1),
            "● AV1 60fps · 10.2M · 解1.4ms · RTT 12ms · 直连"
        );

        // Without encode_us or decode_present_us -> falls back to integer decode_present_ms
        let ms_fallback = ViewerStatus {
            encode_us: None,
            decode_present_us: None,
            decode_present_ms: Some(2),
            ..status.clone()
        };
        assert_eq!(
            format_osd_strip(&ms_fallback, Codec::Av1),
            "● AV1 60fps · 10.2M · 解2ms · RTT 12ms · 直连"
        );

        // Click-through guarantee: hit_test_client never swallows points inside OSD
        let collapsed = OverlayLayout::build(
            &state,
            1280,
            720,
            96,
            ViewerPrefs::default(),
            &status,
            "LAPTOP",
            None,
        )
        .expect("collapsed orb layout");
        assert_eq!(collapsed.width, 34);
        assert_eq!(collapsed.height, 34);
        let osd_cx = (osd_tr.rect.left + osd_tr.rect.right) / 2;
        let osd_cy = (osd_tr.rect.top + osd_tr.rect.bottom) / 2;
        assert_eq!(collapsed.hit_test_client(osd_cx, osd_cy), None);
        assert_eq!(
            collapsed.hit_test_client(12 + 17, 12 + 17),
            Some(OverlayHit::ToggleBar)
        );

        // Even when menu is hidden (hide_floating_button = true), OSD still renders independently
        state.set_hide_floating_button(true);
        assert!(
            OverlayLayout::build(
                &state,
                1280,
                720,
                96,
                ViewerPrefs::default(),
                &status,
                "LAPTOP",
                None,
            )
            .is_none()
        );
        assert!(OsdLayout::build(&state, 1280, 720, 96, &status, Codec::Av1).is_some());
        state.set_hide_floating_button(false);

        // Park orb in center or mid-right below OSD -> OSD stays TopRight
        state.drag_orb_to(600, 300, 1280, 720, 96);
        state.finish_orb_drag(1280, 720, 96);
        assert_eq!(
            OsdLayout::build(&state, 1280, 720, 96, &status, Codec::Av1)
                .expect("osd")
                .corner,
            OsdCorner::TopRight
        );
        state.drag_orb_to(1200, 180, 1280, 720, 96);
        state.finish_orb_drag(1280, 720, 96);
        assert_eq!(
            OsdLayout::build(&state, 1280, 720, 96, &status, Codec::Av1)
                .expect("osd")
                .corner,
            OsdCorner::TopRight
        );

        // Park orb overlapping top-right OSD zone -> OSD dodges to TopLeft!
        state.drag_orb_to(1180, 20, 1280, 720, 96);
        state.finish_orb_drag(1280, 720, 96);
        let osd_tl = OsdLayout::build(&state, 1280, 720, 96, &status, Codec::Av1).expect("osd");
        assert_eq!(osd_tl.corner, OsdCorner::TopLeft);
        assert_eq!(osd_tl.rect.left, 12);
        assert_eq!(osd_tl.rect.top, 12);

        // Park orb in bottom-right -> OSD returns to TopRight!
        state.drag_orb_to(1200, 560, 1280, 720, 96);
        state.finish_orb_drag(1280, 720, 96);
        let osd_back = OsdLayout::build(&state, 1280, 720, 96, &status, Codec::Av1).expect("osd");
        assert_eq!(osd_back.corner, OsdCorner::TopRight);

        // Relay route label with encode + decode
        let relay_status = ViewerStatus {
            route: Some(MemberPathKind::Relay),
            rtt_ms: Some(42),
            ..status
        };
        assert_eq!(
            format_osd_strip(&relay_status, Codec::Hevc),
            "● AV1 60fps · 10.2M · 编2.1/解1.4ms · RTT 42ms · 中继"
        );
    }

    #[test]
    fn free_orb_quadrant_menu_expansion_never_clips_viewport() {
        let prefs = ViewerPrefs::default();
        let status = ViewerStatus {
            phase: ViewerPhase::Live,
            codec: Some(Codec::Av1),
            fps: 60,
            kbps: 10_000,
            route: Some(MemberPathKind::Direct),
            rtt_ms: Some(10),
            ..Default::default()
        };
        let (w, h, dpi) = (1280, 720, 96);

        // (orb_x, orb_y, expect_menu_right_of_orb_left, expect_menu_below_orb)
        for (ox, oy, expand_right, expand_below) in [
            (20, 20, true, true),       // top-left quadrant
            (1220, 20, false, true),    // top-right quadrant
            (20, 660, true, false),     // bottom-left quadrant
            (1220, 660, false, false),  // bottom-right quadrant
            (500, 250, true, true),     // center-left upper
            (780, 480, false, false),   // center-right lower
        ] {
            let mut state = OverlayState::new(false);
            state.drag_orb_to(ox, oy, w, h, dpi);
            state.finish_orb_drag(w, h, dpi);
            state.toggle_expanded();

            let layout = OverlayLayout::build(&state, w, h, dpi, prefs, &status, "LAPTOP", None)
                .expect("expanded layout");
            let menu = layout.menu_rect.expect("menu rect");
            let orb = layout.orb_rect;

            // Entire popup stays strictly inside viewport
            assert!(
                layout.offset_x >= 0
                    && layout.offset_x + layout.width <= w
                    && layout.offset_y >= 0
                    && layout.offset_y + layout.height <= h,
                "overflow at orb ({ox},{oy}): x={} w={} y={} h={}",
                layout.offset_x,
                layout.width,
                layout.offset_y,
                layout.height
            );
            if expand_right {
                assert_eq!(menu.left, orb.left, "left-half orb expands menu rightward");
            } else {
                assert_eq!(menu.right, orb.right, "right-half orb expands menu leftward");
            }
            if expand_below {
                assert!(menu.top > orb.bottom, "upper-half orb expands menu below");
            } else {
                assert!(menu.bottom < orb.top, "lower-half orb expands menu above");
            }
            for btn in &layout.buttons {
                let cx = (btn.rect.left + btn.rect.right) / 2;
                let cy = (btn.rect.top + btn.rect.bottom) / 2;
                assert_eq!(layout.hit_test(cx, cy), Some(btn.hit));
            }
        }
    }

    #[test]
    fn root_menu_has_no_audio_controls_and_hides_display_entry_for_single_monitor() {
        let mut state = OverlayState::new(false);
        state.toggle_expanded();
        let prefs = ViewerPrefs::default();

        // Single display: no "显示器" entry in Root menu
        let single_status = ViewerStatus {
            phase: ViewerPhase::Live,
            route: Some(MemberPathKind::Direct),
            rtt_ms: Some(12),
            displays: DisplayTopology {
                displays: vec![test_display(1, 0, 0, true)],
                active_display_id: Some(1),
                mode_notice: None,
            },
            ..Default::default()
        };
        let root_single =
            OverlayLayout::build(&state, 1280, 720, 96, prefs, &single_status, "LAPTOP", Some(1))
                .expect("root single");
        assert_eq!(root_single.width, MENU_WIDTH_LOGICAL);
        assert!(
            !root_single
                .buttons
                .iter()
                .any(|b| b.hit == OverlayHit::OpenPage(OverlayMenuPage::Displays)),
            "single-display session must not show Displays entry"
        );
        // Zero audio/volume buttons or labels
        for button in &root_single.buttons {
            assert!(
                !button.label.contains("声音")
                    && !button.label.contains("音量")
                    && !button.label.contains("25%")
                    && !button.label.contains("50%")
                    && !button.label.contains("75%")
                    && !button.label.contains("100%"),
                "unexpected audio control in root menu: {}",
                button.label
            );
        }
        assert!(root_single.labels.iter().any(|l| l.text == "LAPTOP"));
        assert!(root_single.labels.iter().any(|l| l.text == "12ms · 直连"));

        // Verify all 6 single-display root rows + orb are clickable
        for required in [
            OverlayHit::ToggleBar,
            OverlayHit::OpenPage(OverlayMenuPage::Quality),
            OverlayHit::ToggleOsd,
            OverlayHit::ToggleImmersiveKeys,
            OverlayHit::ToggleFullscreen,
            OverlayHit::SendCtrlAltDel,
            OverlayHit::Disconnect,
        ] {
            let btn = root_single
                .buttons
                .iter()
                .find(|b| b.hit == required)
                .unwrap_or_else(|| panic!("missing root button {required:?}"));
            let cx = (btn.rect.left + btn.rect.right) / 2;
            let cy = (btn.rect.top + btn.rect.bottom) / 2;
            assert_eq!(root_single.hit_test(cx, cy), Some(required));
        }

        // If Displays sub-page is active and displays shrinks to 1, falls back to Root
        state.set_menu_page(OverlayMenuPage::Displays);
        let fallback =
            OverlayLayout::build(&state, 1280, 720, 96, prefs, &single_status, "LAPTOP", Some(1))
                .expect("fallback root");
        assert_eq!(fallback.menu_page, OverlayMenuPage::Root);
    }

    #[test]
    fn multi_display_subpage_lists_all_displays_vertically_without_squeezing() {
        let mut state = OverlayState::new(false);
        state.toggle_expanded();
        let prefs = ViewerPrefs::default();
        let displays = vec![
            test_display(1, 0, 0, true),
            test_display(2, 1920, 0, false),
            test_display(3, 3840, 0, false),
            test_display(4, 5760, 0, false),
        ];
        let status = ViewerStatus {
            phase: ViewerPhase::Live,
            route: Some(MemberPathKind::Direct),
            rtt_ms: Some(9),
            displays: DisplayTopology {
                displays: displays.clone(),
                active_display_id: Some(2),
                mode_notice: None,
            },
            ..Default::default()
        };

        // Root menu shows Displays entry with active label & total count
        let root = OverlayLayout::build(&state, 1280, 720, 96, prefs, &status, "LAPTOP", Some(2))
            .expect("root");
        let disp_entry = root
            .buttons
            .iter()
            .find(|b| b.hit == OverlayHit::OpenPage(OverlayMenuPage::Displays))
            .expect("displays entry");
        assert_eq!(disp_entry.secondary.as_deref(), Some("显示器 2 / 4"));

        // Drill into Displays vertical sub-page
        state.set_menu_page(OverlayMenuPage::Displays);
        let sub = OverlayLayout::build(&state, 1280, 720, 96, prefs, &status, "LAPTOP", Some(2))
            .expect("displays subpage");
        assert_eq!(sub.menu_page, OverlayMenuPage::Displays);
        assert!(
            sub.buttons
                .iter()
                .any(|b| b.hit == OverlayHit::OpenPage(OverlayMenuPage::Root))
        );

        let mut prev_bottom = 0;
        for id in 1..=4 {
            let btn = sub
                .buttons
                .iter()
                .find(|b| b.hit == OverlayHit::Display(id))
                .unwrap_or_else(|| panic!("missing display row {id}"));
            assert!(
                btn.rect.top >= prev_bottom,
                "display rows must stack vertically without overlap"
            );
            assert!(btn.rect.width() >= 200, "full-width display row");
            assert!(btn.rect.height() >= 34, "comfortable display row height");
            prev_bottom = btn.rect.bottom;
            if id == 1 {
                assert!(btn.label.contains("主屏"));
            }
            assert_eq!(btn.checked, id == 2);
            assert!(
                btn.secondary
                    .as_deref()
                    .is_some_and(|s| s.contains("1920×1080") && s.contains("60Hz"))
            );
            let cx = (btn.rect.left + btn.rect.right) / 2;
            let cy = (btn.rect.top + btn.rect.bottom) / 2;
            assert_eq!(sub.hit_test(cx, cy), Some(OverlayHit::Display(id)));
        }
    }

    #[test]
    fn quality_subpage_disables_unsupported_codecs_and_keeps_all_controls_clickable() {
        let mut state = OverlayState::new(false);
        state.toggle_expanded();
        state.set_menu_page(OverlayMenuPage::Quality);
        let prefs = ViewerPrefs::default();

        // Host only supports H.264 and HEVC (AV1 unsupported)
        let status = ViewerStatus {
            phase: ViewerPhase::Live,
            supported_codecs: vec![Codec::H264, Codec::Hevc],
            ..Default::default()
        };
        let quality =
            OverlayLayout::build(&state, 1280, 720, 96, prefs, &status, "LAPTOP", None)
                .expect("quality subpage");

        let av1 = quality
            .buttons
            .iter()
            .find(|b| b.hit == OverlayHit::Codec(Codec::Av1))
            .expect("AV1 segment");
        assert!(av1.disabled);
        assert_eq!(av1.tone, ButtonTone::Disabled);
        assert_eq!(
            quality.hit_test(
                (av1.rect.left + av1.rect.right) / 2,
                (av1.rect.top + av1.rect.bottom) / 2,
            ),
            None,
            "unsupported codec must not trigger hit_test"
        );

        let hevc = quality
            .buttons
            .iter()
            .find(|b| b.hit == OverlayHit::Codec(Codec::Hevc))
            .expect("HEVC segment");
        assert!(!hevc.disabled);
        assert_eq!(
            quality.hit_test(
                (hevc.rect.left + hevc.rect.right) / 2,
                (hevc.rect.top + hevc.rect.bottom) / 2,
            ),
            Some(OverlayHit::Codec(Codec::Hevc))
        );

        // Empty supported_codecs means unknown capability -> all three codecs clickable
        let unknown_status = ViewerStatus::default();
        let all_open = OverlayLayout::build(
            &state,
            1280,
            720,
            96,
            prefs,
            &unknown_status,
            "LAPTOP",
            None,
        )
        .expect("quality subpage unknown caps");

        let expected_hits = [
            OverlayHit::OpenPage(OverlayMenuPage::Root),
            OverlayHit::Codec(Codec::Av1),
            OverlayHit::Codec(Codec::Hevc),
            OverlayHit::Codec(Codec::H264),
            OverlayHit::HostDisplayMode(HostDisplayMode::KeepHost),
            OverlayHit::HostDisplayMode(HostDisplayMode::UseClient),
            OverlayHit::HostDisplayMode(HostDisplayMode::P1440),
            OverlayHit::HostDisplayMode(HostDisplayMode::P1080),
            OverlayHit::HostDisplayMode(HostDisplayMode::P720),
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
            OverlayHit::ToggleVsync,
            OverlayHit::ToggleConstantFps,
        ];
        assert!(
            !all_open
                .buttons
                .iter()
                .any(|b| matches!(b.hit, OverlayHit::ResolutionCap(_))),
            "redundant ResolutionCap group must be removed in favor of unified Resolution"
        );
        for hit in expected_hits {
            let btn = all_open
                .buttons
                .iter()
                .find(|b| b.hit == hit)
                .unwrap_or_else(|| panic!("missing quality button {hit:?}"));
            assert!(!btn.disabled);
            let cx = (btn.rect.left + btn.rect.right) / 2;
            let cy = (btn.rect.top + btn.rect.bottom) / 2;
            assert_eq!(all_open.hit_test(cx, cy), Some(hit));
            assert!(btn.rect.right <= all_open.width && btn.rect.bottom <= all_open.height);
        }

        // Verify preference mutations
        assert_eq!(
            overlay_hit_patch(prefs, OverlayHit::HostDisplayMode(HostDisplayMode::P1080)),
            Some(ViewerPrefsPatch::UnifiedResolution(HostDisplayMode::P1080))
        );
        assert_eq!(
            apply_overlay_hit(prefs, OverlayHit::HostDisplayMode(HostDisplayMode::P1080)),
            OverlayAction::UpdatePrefs(ViewerPrefs {
                host_display_mode: HostDisplayMode::P1080,
                resolution_cap: EncodeResolutionCap::P1080,
                ..prefs
            })
        );
        assert_eq!(
            apply_overlay_hit(prefs, OverlayHit::ToggleVsync),
            OverlayAction::UpdatePrefs(ViewerPrefs {
                vsync: !prefs.vsync,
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
        assert_eq!(
            apply_overlay_hit(prefs, OverlayHit::MaxBitrate(MaxBitrate::Mbps50)),
            OverlayAction::UpdatePrefs(ViewerPrefs {
                max_bitrate: MaxBitrate::Mbps50,
                ..prefs
            })
        );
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
            apply_overlay_hit(prefs, OverlayHit::ToggleOsd),
            OverlayAction::ToggleOsd
        );
        assert_eq!(
            apply_overlay_hit(prefs, OverlayHit::Disconnect),
            OverlayAction::Disconnect
        );
        assert_eq!(
            apply_overlay_hit(prefs, OverlayHit::Display(2)),
            OverlayAction::SelectDisplay(2)
        );
    }

    #[test]
    fn dropdown_menu_stays_within_bounds_on_compact_and_high_dpi_viewports() {
        let prefs = ViewerPrefs::default();
        let status = ViewerStatus {
            phase: ViewerPhase::Live,
            codec: Some(Codec::H264),
            fps: 60,
            kbps: 12_000,
            route: Some(MemberPathKind::Direct),
            rtt_ms: Some(8),
            displays: DisplayTopology {
                displays: vec![test_display(1, 0, 0, true), test_display(2, 1920, 0, false)],
                active_display_id: Some(1),
                mode_notice: None,
            },
            ..Default::default()
        };

        for page in [
            OverlayMenuPage::Root,
            OverlayMenuPage::Displays,
            OverlayMenuPage::Quality,
        ] {
            let mut state = OverlayState::new(false);
            state.toggle_expanded();
            state.set_menu_page(page);
            for (w, h, dpi) in [(800, 420, 96), (960, 540, 144), (640, 320, 144)] {
                let layout =
                    OverlayLayout::build(&state, w, h, dpi, prefs, &status, "LAPTOP", Some(1))
                        .expect("expanded layout");
                assert!(
                    layout.offset_y >= 0 && layout.offset_y + layout.height <= h,
                    "height overflow on {page:?} at {w}x{h}@{dpi}: y={} h={}",
                    layout.offset_y,
                    layout.height
                );
                assert!(
                    layout.offset_x >= 0 && layout.offset_x + layout.width <= w,
                    "width overflow on {page:?} at {w}x{h}@{dpi}: x={} w={}",
                    layout.offset_x,
                    layout.width
                );
                for btn in &layout.buttons {
                    assert!(
                        btn.rect.left >= 0
                            && btn.rect.right <= layout.width
                            && btn.rect.top >= 0
                            && btn.rect.bottom <= layout.height
                            && btn.rect.bottom > btn.rect.top,
                        "button {:?} out of bounds on {page:?} at {w}x{h}@{dpi}: {:?} vs {}x{}",
                        btn.hit,
                        btn.rect,
                        layout.width,
                        layout.height
                    );
                }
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

    #[test]
    fn fallback_codec_highlights_active_stream_codec_in_root_and_quality_pages() {
        let mut state = OverlayState::new(false);
        state.toggle_expanded();
        let prefs = ViewerPrefs {
            codec: Codec::Av1,
            ..ViewerPrefs::default()
        };
        let status = ViewerStatus {
            phase: ViewerPhase::Live,
            codec: Some(Codec::Hevc),
            supported_codecs: vec![Codec::Hevc, Codec::H264],
            ..Default::default()
        };

        let root = OverlayLayout::build(&state, 1280, 720, 96, prefs, &status, "LAPTOP", None)
            .expect("root menu");
        let quality_row = root
            .buttons
            .iter()
            .find(|b| b.hit == OverlayHit::OpenPage(OverlayMenuPage::Quality))
            .expect("quality entry");
        assert!(
            quality_row
                .secondary
                .as_deref()
                .is_some_and(|s| s.starts_with("HEVC · ")),
            "root quality summary should show active fallback codec HEVC, got {:?}",
            quality_row.secondary
        );

        state.set_menu_page(OverlayMenuPage::Quality);
        let quality = OverlayLayout::build(&state, 1280, 720, 96, prefs, &status, "LAPTOP", None)
            .expect("quality subpage");
        let av1 = quality
            .buttons
            .iter()
            .find(|b| b.hit == OverlayHit::Codec(Codec::Av1))
            .expect("AV1 segment");
        assert!(av1.disabled);
        assert_eq!(av1.tone, ButtonTone::Disabled);
        assert!(!av1.checked);
        assert_eq!(
            quality.hit_test(
                (av1.rect.left + av1.rect.right) / 2,
                (av1.rect.top + av1.rect.bottom) / 2,
            ),
            None
        );

        let hevc = quality
            .buttons
            .iter()
            .find(|b| b.hit == OverlayHit::Codec(Codec::Hevc))
            .expect("HEVC segment");
        assert!(!hevc.disabled);
        assert_eq!(hevc.tone, ButtonTone::Selected);
        assert!(hevc.checked);

        let h264 = quality
            .buttons
            .iter()
            .find(|b| b.hit == OverlayHit::Codec(Codec::H264))
            .expect("H.264 segment");
        assert!(!h264.disabled);
        assert_eq!(h264.tone, ButtonTone::Normal);
        assert!(!h264.checked);
    }

    #[test]
    fn custom_upper_bounds_are_hidden_by_default_and_exposed_independently_when_configured() {
        let mut state = OverlayState::new(false);
        state.toggle_expanded();
        state.set_menu_page(OverlayMenuPage::Quality);
        let status = ViewerStatus::default();

        // Default prefs: strictly 3 FPS buttons (30/60/120) and 7 bitrate chips, zero custom buttons.
        let default_prefs = ViewerPrefs::default();
        let default_layout = OverlayLayout::build(
            &state,
            1280,
            720,
            96,
            default_prefs,
            &status,
            "LAPTOP",
            None,
        )
        .expect("default quality subpage");
        let default_fps_btns: Vec<_> = default_layout
            .buttons
            .iter()
            .filter(|b| matches!(b.hit, OverlayHit::TargetFps(_)))
            .collect();
        assert_eq!(default_fps_btns.len(), 3);
        assert_eq!(
            default_fps_btns
                .iter()
                .map(|b| b.label.as_str())
                .collect::<Vec<_>>(),
            vec!["30 FPS", "60 FPS", "120 FPS"]
        );
        let default_bitrate_btns: Vec<_> = default_layout
            .buttons
            .iter()
            .filter(|b| matches!(b.hit, OverlayHit::MaxBitrate(_)))
            .collect();
        assert_eq!(default_bitrate_btns.len(), 7);
        assert!(
            !default_bitrate_btns
                .iter()
                .any(|b| matches!(b.hit, OverlayHit::MaxBitrate(MaxBitrate::CustomMbps(_))))
        );

        // Configure only custom_max_fps -> 4 FPS slots, bitrate still 7 chips (independent!).
        let fps_only_prefs = ViewerPrefs {
            custom_max_fps: Some(160),
            target_fps: TargetFps::Custom(160),
            ..default_prefs
        };
        let fps_only_layout = OverlayLayout::build(
            &state,
            1280,
            720,
            96,
            fps_only_prefs,
            &status,
            "LAPTOP",
            None,
        )
        .expect("fps-only quality subpage");
        let fps_btns: Vec<_> = fps_only_layout
            .buttons
            .iter()
            .filter(|b| matches!(b.hit, OverlayHit::TargetFps(_)))
            .collect();
        assert_eq!(fps_btns.len(), 4);
        assert_eq!(
            fps_btns.iter().map(|b| b.label.as_str()).collect::<Vec<_>>(),
            vec!["30", "60", "120", "160"]
        );
        assert_eq!(fps_btns[3].hit, OverlayHit::TargetFps(TargetFps::Custom(160)));
        assert!(fps_btns[3].checked);
        assert_eq!(
            fps_only_layout
                .buttons
                .iter()
                .filter(|b| matches!(b.hit, OverlayHit::MaxBitrate(_)))
                .count(),
            7
        );

        // Configure only custom_max_bitrate_mbps -> 3 FPS slots, 8 bitrate chips filling row 2 col 4 with zero height growth!
        let bitrate_only_prefs = ViewerPrefs {
            custom_max_bitrate_mbps: Some(150),
            max_bitrate: MaxBitrate::CustomMbps(150),
            ..default_prefs
        };
        let bitrate_only_layout = OverlayLayout::build(
            &state,
            1280,
            720,
            96,
            bitrate_only_prefs,
            &status,
            "LAPTOP",
            None,
        )
        .expect("bitrate-only quality subpage");
        assert_eq!(
            bitrate_only_layout
                .buttons
                .iter()
                .filter(|b| matches!(b.hit, OverlayHit::TargetFps(_)))
                .count(),
            3
        );
        let bitrate_btns: Vec<_> = bitrate_only_layout
            .buttons
            .iter()
            .filter(|b| matches!(b.hit, OverlayHit::MaxBitrate(_)))
            .collect();
        assert_eq!(bitrate_btns.len(), 8);
        let custom_chip = bitrate_btns.last().expect("custom bitrate chip");
        assert_eq!(
            custom_chip.hit,
            OverlayHit::MaxBitrate(MaxBitrate::CustomMbps(150))
        );
        assert_eq!(custom_chip.label, "150M");
        assert!(custom_chip.checked);
        assert_eq!(
            custom_chip.rect.top,
            bitrate_btns[4].rect.top,
            "custom bitrate chip occupies row 2 slot 4"
        );
        assert_eq!(
            bitrate_only_layout.height, default_layout.height,
            "adding custom bitrate chip must add zero vertical height"
        );

        // Both configured: Root summary renders custom FPS and bitrate cleanly.
        let both_prefs = ViewerPrefs {
            custom_max_fps: Some(160),
            target_fps: TargetFps::Custom(160),
            custom_max_bitrate_mbps: Some(150),
            max_bitrate: MaxBitrate::CustomMbps(150),
            ..default_prefs
        };
        state.set_menu_page(OverlayMenuPage::Root);
        let root =
            OverlayLayout::build(&state, 1280, 720, 96, both_prefs, &status, "LAPTOP", None)
                .expect("root summary");
        let quality_row = root
            .buttons
            .iter()
            .find(|b| b.hit == OverlayHit::OpenPage(OverlayMenuPage::Quality))
            .expect("quality row");
        assert_eq!(quality_row.secondary.as_deref(), Some("AV1 · 160 · 150M"));
    }

    #[test]
    fn unified_resolution_renders_five_modes_and_mode_notice_label() {
        let mut state = OverlayState::new(false);
        state.toggle_expanded();
        state.set_menu_page(OverlayMenuPage::Quality);
        let prefs = ViewerPrefs {
            host_display_mode: HostDisplayMode::P1440,
            resolution_cap: EncodeResolutionCap::P1440,
            ..ViewerPrefs::default()
        };
        let status = ViewerStatus {
            phase: ViewerPhase::Live,
            displays: DisplayTopology {
                displays: vec![test_display(1, 0, 0, true)],
                active_display_id: Some(1),
                mode_notice: Some("主机不支持 2K 切屏，已改用 1440p 编码缩放".into()),
            },
            ..Default::default()
        };

        let layout = OverlayLayout::build(&state, 1280, 720, 96, prefs, &status, "LAPTOP", Some(1))
            .expect("quality with mode_notice");
        let res_btns: Vec<_> = layout
            .buttons
            .iter()
            .filter(|b| matches!(b.hit, OverlayHit::HostDisplayMode(_)))
            .collect();
        assert_eq!(res_btns.len(), 5);
        assert_eq!(
            res_btns.iter().map(|b| b.label.as_str()).collect::<Vec<_>>(),
            vec!["保持主机", "匹配本机", "2K", "1080p", "720p"]
        );
        // Row 1 (2 slots) sits above Row 2 (3 slots)
        assert_eq!(res_btns[0].rect.top, res_btns[1].rect.top);
        assert!(res_btns[2].rect.top > res_btns[0].rect.bottom);
        assert_eq!(res_btns[2].rect.top, res_btns[3].rect.top);
        assert_eq!(res_btns[3].rect.top, res_btns[4].rect.top);
        assert!(res_btns[2].checked);

        let notice = layout
            .labels
            .iter()
            .find(|l| l.style == LabelStyle::Notice)
            .expect("mode_notice label");
        assert_eq!(notice.text, "主机不支持 2K 切屏，已改用 1440p 编码缩放");
        assert!(
            notice.rect.top >= res_btns[2].rect.bottom,
            "mode_notice should sit directly below the resolution rows"
        );
        let fps_section = layout
            .labels
            .iter()
            .find(|l| l.style == LabelStyle::SectionTitle && l.text == "目标帧率")
            .expect("fps section");
        assert!(
            notice.rect.bottom <= fps_section.rect.top,
            "mode_notice must not overlap the next section"
        );
    }

    #[test]
    fn osd_strip_includes_encoded_stream_resolution_when_present() {
        let status = ViewerStatus {
            phase: ViewerPhase::Live,
            codec: Some(Codec::Av1),
            stream_width: Some(2560),
            stream_height: Some(1440),
            fps: 120,
            kbps: 18_400,
            encode_us: Some(2_100),
            decode_present_us: Some(1_400),
            route: Some(MemberPathKind::Direct),
            rtt_ms: Some(1),
            ..Default::default()
        };
        assert_eq!(
            format_osd_strip(&status, Codec::H264),
            "● AV1 2560×1440 120fps · 18.4M · 编2.1/解1.4ms · RTT 1ms · 直连"
        );
    }

    #[test]
    fn peer_caps_projection_isolates_custom_overlay_slots_between_peers() {
        use miocube_types::desktop_stream::PeerStreamCaps;

        let mut state = OverlayState::new(false);
        state.toggle_expanded();
        state.set_menu_page(OverlayMenuPage::Quality);
        let status = ViewerStatus::default();

        let base = ViewerPrefs {
            target_fps: TargetFps::Custom(240),
            max_bitrate: MaxBitrate::CustomMbps(200),
            ..ViewerPrefs::default()
        };

        // Peer A configured with 240 FPS / 200M shows the extra custom slots selected.
        let peer_a = base.with_peer_caps(PeerStreamCaps {
            custom_max_fps: Some(240),
            custom_max_bitrate_mbps: Some(200),
        });
        let layout_a =
            OverlayLayout::build(&state, 1280, 720, 96, peer_a, &status, "PEER-A", None)
                .expect("peer A quality layout");
        let fps_a: Vec<_> = layout_a
            .buttons
            .iter()
            .filter(|b| matches!(b.hit, OverlayHit::TargetFps(_)))
            .collect();
        assert_eq!(fps_a.len(), 4);
        assert_eq!(fps_a[3].label, "240");
        assert!(fps_a[3].checked);
        let bitrate_a: Vec<_> = layout_a
            .buttons
            .iter()
            .filter(|b| matches!(b.hit, OverlayHit::MaxBitrate(_)))
            .collect();
        assert_eq!(bitrate_a.len(), 8);
        assert_eq!(bitrate_a[7].label, "200M");
        assert!(bitrate_a[7].checked);

        // Peer B with default empty caps hides custom slots and clamps back to 120 FPS / 50M.
        let peer_b = base.with_peer_caps(PeerStreamCaps::default());
        let layout_b =
            OverlayLayout::build(&state, 1280, 720, 96, peer_b, &status, "PEER-B", None)
                .expect("peer B quality layout");
        let fps_b: Vec<_> = layout_b
            .buttons
            .iter()
            .filter(|b| matches!(b.hit, OverlayHit::TargetFps(_)))
            .collect();
        assert_eq!(fps_b.len(), 3);
        assert_eq!(fps_b[2].hit, OverlayHit::TargetFps(TargetFps::Fps120));
        assert!(fps_b[2].checked);
        let bitrate_b: Vec<_> = layout_b
            .buttons
            .iter()
            .filter(|b| matches!(b.hit, OverlayHit::MaxBitrate(_)))
            .collect();
        assert_eq!(bitrate_b.len(), 7);
        assert_eq!(bitrate_b[6].hit, OverlayHit::MaxBitrate(MaxBitrate::Mbps50));
        assert!(bitrate_b[6].checked);
    }

    #[test]
    fn lag_classifier_never_false_positives_on_vsync_static_screen_or_fast_relay() {
        let mut classifier = LagClassifier::new();
        let t0 = Instant::now();
        let prefs = ViewerPrefs {
            vsync: true,
            target_fps: TargetFps::Fps60,
            ..ViewerPrefs::default()
        };

        // 1) 60Hz VSync wait (`decode_present_us = 15_000`) with 0 drops must NEVER alert.
        let vsync_status = ViewerStatus {
            phase: ViewerPhase::Live,
            fps: 60,
            encode_us: Some(2_200),
            decode_present_us: Some(15_000),
            decode_present_ms: Some(15),
            route: Some(MemberPathKind::Direct),
            rtt_ms: Some(8),
            ..ViewerStatus::default()
        };
        for sec in 0..=8 {
            assert_eq!(
                classifier.observe(&vsync_status, prefs, 0, t0 + Duration::from_secs(sec)),
                None,
                "60Hz VSync wait at sec={sec} must not trigger LocalDecodeSlow"
            );
        }

        // 2) Static screen with low FPS (or 0 FPS with stale encode_us) must NEVER alert.
        let static_low_fps = ViewerStatus {
            phase: ViewerPhase::Live,
            fps: 2,
            kbps: 80,
            encode_us: Some(2_000),
            decode_present_us: Some(14_000),
            route: Some(MemberPathKind::Direct),
            rtt_ms: Some(10),
            ..ViewerStatus::default()
        };
        for sec in 9..=16 {
            assert_eq!(
                classifier.observe(&static_low_fps, prefs, 0, t0 + Duration::from_secs(sec)),
                None,
                "static low-FPS screen must not alert"
            );
        }
        let static_zero_fps = ViewerStatus {
            phase: ViewerPhase::Live,
            fps: 0,
            encode_us: Some(15_500),
            route: Some(MemberPathKind::Direct),
            rtt_ms: Some(10),
            ..ViewerStatus::default()
        };
        for sec in 17..=24 {
            assert_eq!(
                classifier.observe(&static_zero_fps, prefs, 0, t0 + Duration::from_secs(sec)),
                None,
                "0-FPS static desktop must not alert HostEncodeBusy"
            );
        }

        // 3) Fast relay (< 80ms) must NEVER alert.
        let fast_relay = ViewerStatus {
            phase: ViewerPhase::Live,
            fps: 60,
            encode_us: Some(2_000),
            decode_present_us: Some(15_000),
            route: Some(MemberPathKind::Relay),
            rtt_ms: Some(79),
            ..ViewerStatus::default()
        };
        for sec in 25..=33 {
            assert_eq!(
                classifier.observe(&fast_relay, prefs, 0, t0 + Duration::from_secs(sec)),
                None,
                "relay < 80ms must not trigger RelaySlow"
            );
        }
    }

    #[test]
    fn slow_relay_activates_after_four_seconds_renders_badge_and_stays_dismissed_for_session() {
        let mut state = OverlayState::new(false);
        state.toggle_expanded();
        let prefs = ViewerPrefs::default();
        let t0 = Instant::now();
        let slow_relay = ViewerStatus {
            phase: ViewerPhase::Live,
            fps: 60,
            encode_us: Some(2_000),
            decode_present_us: Some(15_000),
            route: Some(MemberPathKind::Relay),
            rtt_ms: Some(168),
            ..ViewerStatus::default()
        };

        // Before 4s continuous degradation: no hint.
        assert_eq!(state.observe_stream_health(&slow_relay, prefs, 0, t0), None);
        assert_eq!(
            state.observe_stream_health(&slow_relay, prefs, 0, t0 + Duration::from_millis(3_500)),
            None
        );

        // At 4s: activates `中转较慢 · 168ms`.
        let hint = state
            .observe_stream_health(&slow_relay, prefs, 0, t0 + Duration::from_secs(4))
            .expect("slow relay hint after 4s");
        assert_eq!(hint.reason, LagReason::RelaySlow);
        assert_eq!(hint.rtt_ms, Some(168));
        assert_eq!(hint.label(), "中转较慢 · 168ms");

        // Expanded root menu shows amber Notice label + clickable `×` dismiss chip.
        let layout = OverlayLayout::build(&state, 1280, 720, 96, prefs, &slow_relay, "LAPTOP", None)
            .expect("expanded layout with lag hint");
        assert_eq!(layout.lag_hint, Some(hint));
        let notice = layout
            .labels
            .iter()
            .find(|l| l.style == LabelStyle::Notice)
            .expect("amber lag notice label");
        assert_eq!(notice.text, "中转较慢 · 168ms");
        let dismiss = layout
            .buttons
            .iter()
            .find(|b| b.hit == OverlayHit::DismissLagHint(LagReason::RelaySlow))
            .expect("dismiss × button");
        assert_eq!(dismiss.label, "×");
        let cx = (dismiss.rect.left + dismiss.rect.right) / 2;
        let cy = (dismiss.rect.top + dismiss.rect.bottom) / 2;
        assert_eq!(
            layout.hit_test(cx, cy),
            Some(OverlayHit::DismissLagHint(LagReason::RelaySlow))
        );

        // Clicking `×` silences `RelaySlow` for the entire viewing session.
        assert!(state.handle_local_hit(OverlayHit::DismissLagHint(LagReason::RelaySlow)));
        assert!(state.is_lag_hint_dismissed(LagReason::RelaySlow));
        assert_eq!(state.active_lag_hint(), None);

        // Rebuilt layout no longer shows the badge or `×` button.
        let after_dismiss =
            OverlayLayout::build(&state, 1280, 720, 96, prefs, &slow_relay, "LAPTOP", None)
                .expect("expanded layout after dismiss");
        assert_eq!(after_dismiss.lag_hint, None);
        assert!(
            !after_dismiss
                .buttons
                .iter()
                .any(|b| matches!(b.hit, OverlayHit::DismissLagHint(_)))
        );

        // Even after recovering and becoming slow again in the same session, `中转较慢` never returns.
        let fast_direct = ViewerStatus {
            route: Some(MemberPathKind::Direct),
            rtt_ms: Some(10),
            ..slow_relay.clone()
        };
        assert_eq!(
            state.observe_stream_health(&fast_direct, prefs, 0, t0 + Duration::from_secs(5)),
            None
        );
        assert_eq!(
            state.observe_stream_health(&fast_direct, prefs, 0, t0 + Duration::from_secs(8)),
            None
        );
        assert_eq!(
            state.observe_stream_health(&slow_relay, prefs, 0, t0 + Duration::from_secs(9)),
            None
        );
        assert_eq!(
            state.observe_stream_health(&slow_relay, prefs, 0, t0 + Duration::from_secs(15)),
            None
        );

        // New session (`Closed` -> `Live`) resets dismissal so slow relay can report again.
        let closed = ViewerStatus {
            phase: ViewerPhase::Closed,
            ..ViewerStatus::default()
        };
        assert_eq!(
            state.observe_stream_health(&closed, prefs, 0, t0 + Duration::from_secs(16)),
            None
        );
        assert!(!state.is_lag_hint_dismissed(LagReason::RelaySlow));
        assert_eq!(
            state.observe_stream_health(&slow_relay, prefs, 0, t0 + Duration::from_secs(17)),
            None
        );
        assert_eq!(
            state
                .observe_stream_health(&slow_relay, prefs, 0, t0 + Duration::from_secs(21))
                .map(|h| h.reason),
            Some(LagReason::RelaySlow)
        );
    }

    #[test]
    fn lag_classifier_covers_all_causes_priority_and_two_second_recovery() {
        let t0 = Instant::now();
        let prefs_60 = ViewerPrefs {
            vsync: true,
            target_fps: TargetFps::Fps60,
            ..ViewerPrefs::default()
        };
        let prefs_120 = ViewerPrefs {
            vsync: true,
            target_fps: TargetFps::Fps120,
            ..ViewerPrefs::default()
        };

        // 1) Reconnecting > 2s -> `正在重连`, and auto-clears after >= 2s healthy.
        let mut c = LagClassifier::new();
        let reconnecting = ViewerStatus {
            phase: ViewerPhase::Reconnecting,
            ..ViewerStatus::default()
        };
        let healthy = ViewerStatus {
            phase: ViewerPhase::Live,
            fps: 60,
            encode_us: Some(2_000),
            decode_present_us: Some(15_000),
            route: Some(MemberPathKind::Direct),
            rtt_ms: Some(10),
            ..ViewerStatus::default()
        };
        assert_eq!(c.observe(&reconnecting, prefs_60, 0, t0), None);
        assert_eq!(
            c.observe(&reconnecting, prefs_60, 0, t0 + Duration::from_secs(2)),
            None
        );
        let hint = c
            .observe(&reconnecting, prefs_60, 0, t0 + Duration::from_millis(2_100))
            .expect("reconnecting after >2s");
        assert_eq!(hint.reason, LagReason::Reconnecting);
        assert_eq!(hint.label(), "正在重连");
        // Healthy for 1.5s still retains hint (anti-flap); 2s clears it.
        assert!(
            c.observe(&healthy, prefs_60, 0, t0 + Duration::from_secs(3))
                .is_some()
        );
        assert!(
            c.observe(&healthy, prefs_60, 0, t0 + Duration::from_millis(4_500))
                .is_some()
        );
        assert_eq!(
            c.observe(&healthy, prefs_60, 0, t0 + Duration::from_secs(5)),
            None
        );

        // 2) HostEncodeBusy: 60fps >= 12ms & >85% budget, and 120fps >= 7.5ms with low FPS.
        let mut c = LagClassifier::new();
        let enc_busy_60 = ViewerStatus {
            phase: ViewerPhase::Live,
            fps: 42,
            encode_us: Some(15_000),
            route: Some(MemberPathKind::Direct),
            rtt_ms: Some(10),
            ..ViewerStatus::default()
        };
        assert_eq!(c.observe(&enc_busy_60, prefs_60, 0, t0), None);
        let hint = c
            .observe(&enc_busy_60, prefs_60, 0, t0 + Duration::from_secs(4))
            .expect("60fps host encode busy");
        assert_eq!(hint.reason, LagReason::HostEncodeBusy);
        assert_eq!(hint.label(), "对方编码满");

        let mut c = LagClassifier::new();
        let enc_busy_120 = ViewerStatus {
            phase: ViewerPhase::Live,
            fps: 80,
            encode_us: Some(7_800),
            route: Some(MemberPathKind::Direct),
            rtt_ms: Some(6),
            ..ViewerStatus::default()
        };
        assert_eq!(c.observe(&enc_busy_120, prefs_120, 0, t0), None);
        let hint = c
            .observe(&enc_busy_120, prefs_120, 0, t0 + Duration::from_secs(4))
            .expect("120fps host encode busy");
        assert_eq!(hint.reason, LagReason::HostEncodeBusy);

        // 3) LocalDecodeSlow: via recent_decode_drops >= 6 (with VSync ON) or decode_present_us >= 22ms (with VSync OFF).
        let mut c = LagClassifier::new();
        assert_eq!(c.observe(&healthy, prefs_60, 6, t0), None);
        let hint = c
            .observe(&healthy, prefs_60, 6, t0 + Duration::from_secs(4))
            .expect("local decode slow via drops");
        assert_eq!(hint.reason, LagReason::LocalDecodeSlow);
        assert_eq!(hint.label(), "本机解码慢");

        let mut c = LagClassifier::new();
        let prefs_no_vsync = ViewerPrefs {
            vsync: false,
            ..prefs_60
        };
        let slow_dec = ViewerStatus {
            decode_present_us: Some(23_000),
            ..healthy.clone()
        };
        assert_eq!(c.observe(&slow_dec, prefs_no_vsync, 0, t0), None);
        let hint = c
            .observe(&slow_dec, prefs_no_vsync, 0, t0 + Duration::from_secs(4))
            .expect("local decode slow via !vsync decode_present_us");
        assert_eq!(hint.reason, LagReason::LocalDecodeSlow);

        // 4) NetworkJitter: Direct RTT >= 150ms, repeated media_resets, or surging audio_underruns.
        let mut c = LagClassifier::new();
        let high_direct_rtt = ViewerStatus {
            route: Some(MemberPathKind::Direct),
            rtt_ms: Some(175),
            ..healthy.clone()
        };
        assert_eq!(c.observe(&high_direct_rtt, prefs_60, 0, t0), None);
        let hint = c
            .observe(&high_direct_rtt, prefs_60, 0, t0 + Duration::from_secs(4))
            .expect("direct high rtt jitter");
        assert_eq!(hint.reason, LagReason::NetworkJitter);
        assert_eq!(hint.label(), "网络波动 · 175ms");

        let mut c = LagClassifier::new();
        for step in 0..=5u64 {
            let s = ViewerStatus {
                media_resets: step,
                ..healthy.clone()
            };
            let res = c.observe(&s, prefs_60, 0, t0 + Duration::from_secs(step));
            if step == 5 {
                let hint = res.expect("repeated media_resets jitter");
                assert_eq!(hint.reason, LagReason::NetworkJitter);
                assert_eq!(hint.label(), "网络波动");
            }
        }

        let mut c = LagClassifier::new();
        for step in 0..=6u64 {
            let s = ViewerStatus {
                audio_underruns: step * 4,
                ..healthy.clone()
            };
            let res = c.observe(&s, prefs_60, 0, t0 + Duration::from_secs(step));
            if step == 6 {
                let hint = res.expect("surging audio_underruns jitter");
                assert_eq!(hint.reason, LagReason::NetworkJitter);
                assert_eq!(hint.label(), "网络波动");
            }
        }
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

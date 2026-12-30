//! MioCube's v3 palette and composable NSH controls.

use std::{cell::Cell, rc::Rc};

use nsh_base::{ButtonElement, ProgressElement, Theme, button, dialog, progress};
use nsh_core::{
    Color, LineHeight,
    element::{self, IntoChild, set_color_scheme, set_tokens},
    prelude::*,
};

use crate::ui_icons::{UiIcon, icon_view};

pub const RADIUS_SM: f32 = 6.0;
pub const RADIUS_MD: f32 = 10.0;
#[cfg(any(windows, test, not(feature = "host-runtime")))]
pub const RADIUS_LG: f32 = 14.0;
pub const RAIL_WIDTH: f32 = 72.0;

const fn color(hex: u32) -> Color {
    rgb(hex).to_packed()
}

/// Per-host harmonious jewel tone palette (Dev v18 7-tone system:
/// indigo, teal, blue, violet, amber, rose, cyan).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostTonePalette {
    pub bg: Color,
    pub fg: Color,
    pub border: Color,
    pub pill_bg: Color,
}

pub const HOST_TONES_LIGHT: [HostTonePalette; 7] = [
    // 0: indigo
    HostTonePalette {
        bg: Color::rgba(79, 70, 229, 34),
        fg: color(0x3730a3),
        border: Color::rgba(79, 70, 229, 51),
        pill_bg: Color::rgba(79, 70, 229, 23),
    },
    // 1: teal
    HostTonePalette {
        bg: Color::rgba(13, 148, 136, 34),
        fg: color(0x0f766e),
        border: Color::rgba(13, 148, 136, 51),
        pill_bg: Color::rgba(13, 148, 136, 23),
    },
    // 2: blue
    HostTonePalette {
        bg: Color::rgba(37, 99, 235, 34),
        fg: color(0x1d4ed8),
        border: Color::rgba(37, 99, 235, 51),
        pill_bg: Color::rgba(37, 99, 235, 23),
    },
    // 3: violet
    HostTonePalette {
        bg: Color::rgba(124, 58, 237, 34),
        fg: color(0x6d28d9),
        border: Color::rgba(124, 58, 237, 51),
        pill_bg: Color::rgba(124, 58, 237, 23),
    },
    // 4: amber
    HostTonePalette {
        bg: Color::rgba(217, 119, 6, 36),
        fg: color(0x9a5200),
        border: Color::rgba(217, 119, 6, 56),
        pill_bg: Color::rgba(217, 119, 6, 26),
    },
    // 5: rose
    HostTonePalette {
        bg: Color::rgba(225, 29, 72, 31),
        fg: color(0xbe123c),
        border: Color::rgba(225, 29, 72, 51),
        pill_bg: Color::rgba(225, 29, 72, 23),
    },
    // 6: cyan
    HostTonePalette {
        bg: Color::rgba(8, 145, 178, 34),
        fg: color(0x0e7490),
        border: Color::rgba(8, 145, 178, 51),
        pill_bg: Color::rgba(8, 145, 178, 23),
    },
];

pub const HOST_TONES_DARK: [HostTonePalette; 7] = [
    // 0: indigo
    HostTonePalette {
        bg: Color::rgba(129, 140, 248, 54),
        fg: color(0xc7d2fe),
        border: Color::rgba(165, 180, 252, 61),
        pill_bg: Color::rgba(129, 140, 248, 38),
    },
    // 1: teal
    HostTonePalette {
        bg: Color::rgba(45, 212, 191, 51),
        fg: color(0x99f6e4),
        border: Color::rgba(94, 234, 212, 56),
        pill_bg: Color::rgba(45, 212, 191, 36),
    },
    // 2: blue
    HostTonePalette {
        bg: Color::rgba(96, 165, 250, 54),
        fg: color(0xbfdbfe),
        border: Color::rgba(147, 197, 253, 61),
        pill_bg: Color::rgba(96, 165, 250, 38),
    },
    // 3: violet
    HostTonePalette {
        bg: Color::rgba(167, 139, 250, 54),
        fg: color(0xddd6fe),
        border: Color::rgba(196, 181, 253, 61),
        pill_bg: Color::rgba(167, 139, 250, 38),
    },
    // 4: amber
    HostTonePalette {
        bg: Color::rgba(251, 191, 36, 51),
        fg: color(0xfde68a),
        border: Color::rgba(252, 211, 77, 61),
        pill_bg: Color::rgba(251, 191, 36, 38),
    },
    // 5: rose
    HostTonePalette {
        bg: Color::rgba(251, 113, 133, 51),
        fg: color(0xfecdd3),
        border: Color::rgba(253, 164, 175, 61),
        pill_bg: Color::rgba(251, 113, 133, 38),
    },
    // 6: cyan
    HostTonePalette {
        bg: Color::rgba(34, 211, 238, 51),
        fg: color(0xa5f3fc),
        border: Color::rgba(103, 232, 249, 61),
        pill_bg: Color::rgba(34, 211, 238, 38),
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiPalette {
    pub bg_outer: Color,
    pub bg_rail: Color,
    pub bg_canvas: Color,
    pub bg_card: Color,
    pub bg_elevated: Color,
    pub bg_dialog_footer: Color,
    pub bg_well: Color,
    pub bg_subtle: Color,
    pub bg_hover: Color,
    pub border: Color,
    pub border_strong: Color,
    pub switch_off_border: Color,
    pub ctrl_border_bottom: Color,
    pub card_hover_border: Color,
    pub text_1: Color,
    pub text_2: Color,
    pub text_3: Color,
    pub accent: Color,
    pub accent_hover: Color,
    pub accent_soft: Color,
    pub accent_border: Color,
    pub accent_border_strong: Color,
    pub accent_ink: Color,
    pub primary_container: Color,
    pub on_primary_container: Color,
    pub host_tones: [HostTonePalette; 7],
    pub green: Color,
    pub green_soft: Color,
    pub green_border: Color,
    pub amber: Color,
    pub amber_soft: Color,
    pub amber_border: Color,
    pub amber_ink: Color,
    pub red: Color,
    pub red_soft: Color,
    pub red_border: Color,
    pub red_hover: Color,
    pub red_ink: Color,
    pub dot_offline: Color,
    pub progress_track: Color,

    pub on_accent: Color,
    pub on_red: Color,
    pub banner_blue_bg: Color,
    pub note_blue_ink: Color,
    pub green_ink: Color,

    pub terminal_bg: Color,
    pub terminal_header: Color,
    pub terminal_border: Color,
    pub terminal_text: Color,
    pub terminal_muted: Color,
    pub terminal_prompt: Color,
    pub terminal_ok: Color,
    pub toast_bg: Color,
    pub toast_text: Color,
    pub stream_bg: Color,
    pub stream_text: Color,
    pub stream_muted: Color,
}

impl UiPalette {
    pub const fn light() -> Self {
        Self {
            bg_outer: color(0xebedf0),
            bg_rail: color(0xf5f5f7),
            bg_canvas: color(0xf5f5f7),
            bg_card: color(0xffffff),
            bg_elevated: color(0xffffff),
            bg_dialog_footer: color(0xf3f3f3),
            bg_well: color(0xededf2),
            bg_subtle: color(0xf0f0f4),
            bg_hover: color(0xe8e8ed),
            border: color(0xe5e5ea),
            border_strong: color(0xd1d1d6),
            switch_off_border: Color::rgba(0, 0, 0, 112),
            ctrl_border_bottom: Color::rgba(0, 0, 0, 41),
            card_hover_border: color(0xc7c7cc),
            text_1: color(0x1d1d1f),
            text_2: color(0x6e6e73),
            text_3: color(0x8e8e93),
            accent: color(0x007aff),
            accent_hover: color(0x0062cc),
            accent_soft: color(0xedf5ff),
            accent_border: color(0xc6dfff),
            accent_border_strong: color(0xa5ccff),
            accent_ink: color(0x0055b3),
            primary_container: color(0xd8e8ff),
            on_primary_container: color(0x003373),
            host_tones: HOST_TONES_LIGHT,
            green: color(0x28cd41),
            green_soft: color(0xebfaee),
            green_border: color(0xb7efc2),
            amber: color(0xff9f0a),
            amber_soft: color(0xfff7e6),
            amber_border: color(0xffe0a3),
            amber_ink: color(0x9a5b00),
            red: color(0xff3b30),
            red_soft: color(0xfff0ef),
            red_border: color(0xffcac7),
            red_hover: color(0xffe2e0),
            red_ink: color(0xa61c14),
            dot_offline: color(0xc7c7cc),
            progress_track: color(0xe5e5ea),
            on_accent: color(0xffffff),
            on_red: color(0xffffff),
            banner_blue_bg: color(0xedf5ff),
            note_blue_ink: color(0x004a99),
            green_ink: color(0x157a28),
            terminal_bg: color(0x14171f),
            terminal_header: color(0x1c202b),
            terminal_border: color(0x272d3b),
            terminal_text: color(0xe5ecf6),
            terminal_muted: color(0x94a3b8),
            terminal_prompt: color(0x60a5fa),
            terminal_ok: color(0x30d158),
            toast_bg: color(0x1c1c1e),
            toast_text: color(0xf8fafc),
            stream_bg: color(0x1c1c1e),
            stream_text: color(0xf5f5f7),
            stream_muted: color(0xaeb4be),
        }
    }

    pub const fn dark() -> Self {
        Self {
            bg_outer: color(0x0b1120),
            bg_rail: color(0x111a2b),
            bg_canvas: color(0x0f172a),
            bg_card: color(0x1e293b),
            bg_elevated: color(0x1e293b),
            bg_dialog_footer: color(0x161f30),
            bg_well: color(0x141d2e),
            bg_subtle: color(0x182335),
            bg_hover: color(0x293950),
            border: color(0x334155),
            border_strong: color(0x64748b),
            switch_off_border: Color::rgba(255, 255, 255, 138),
            ctrl_border_bottom: Color::rgba(255, 255, 255, 24),
            card_hover_border: color(0x94a3b8),
            text_1: color(0xf8fafc),
            text_2: color(0xcbd5e1),
            text_3: color(0xa3b3c9),
            accent: color(0x60a5fa),
            accent_hover: color(0x93c5fd),
            accent_soft: color(0x172b4d),
            accent_border: color(0x2d4d7f),
            accent_border_strong: color(0x4168a1),
            accent_ink: color(0xbfdbfe),
            primary_container: color(0x1b3a66),
            on_primary_container: color(0xd8e8ff),
            host_tones: HOST_TONES_DARK,
            green: color(0x4ade80),
            green_soft: color(0x102e24),
            green_border: color(0x256249),
            amber: color(0xfbbf24),
            amber_soft: color(0x382b16),
            amber_border: color(0x77551e),
            amber_ink: color(0xfde68a),
            red: color(0xfca5a5),
            red_soft: color(0x3a2029),
            red_border: color(0x814453),
            red_hover: color(0x522934),
            red_ink: color(0xfecaca),
            dot_offline: color(0x64748b),
            progress_track: color(0x334155),
            on_accent: color(0x0b1120),
            on_red: color(0x0b1120),
            banner_blue_bg: color(0x182f55),
            note_blue_ink: color(0xbfdbfe),
            green_ink: color(0xbbf7d0),
            ..Self::light()
        }
    }
    pub const fn is_dark(&self) -> bool {
        let c = self.bg_canvas.0;
        let r = ((c >> 24) & 0xff) as u16;
        let g = ((c >> 16) & 0xff) as u16;
        let b = ((c >> 8) & 0xff) as u16;
        (r + g + b) < 384
    }
}

pub const fn palette(dark: bool) -> UiPalette {
    if dark {
        UiPalette::dark()
    } else {
        UiPalette::light()
    }
}

/// Installs the palette's semantic equivalents for base controls. Call within
/// the active NSH host; the caller resolves a System preference before here.
pub fn apply_v3_theme(dark: bool) {
    apply_v3_theme_with_palette(dark, palette(dark));
}

#[allow(dead_code)]
pub fn apply_v3_theme_with_palette(dark: bool, p: UiPalette) {
    let mut theme = Theme::default();
    for (name, value) in [
        ("background", p.bg_canvas),
        ("foreground", p.text_1),
        ("card", p.bg_card),
        ("card-foreground", p.text_1),
        ("popover", p.bg_elevated),
        ("popover-foreground", p.text_1),
        ("primary", p.accent),
        ("primary-foreground", p.on_accent),
        ("secondary", p.bg_subtle),
        ("secondary-foreground", p.text_1),
        ("muted", p.bg_subtle),
        ("muted-foreground", p.text_2),
        ("accent", p.accent_soft),
        ("accent-foreground", p.accent_ink),
        ("destructive", p.red),
        ("destructive-foreground", p.on_red),
        ("border", p.border),
        ("input", p.border_strong),
        ("ring", p.accent),
        ("sidebar", p.bg_rail),
        ("sidebar-foreground", p.text_2),
        ("sidebar-primary", p.accent),
        ("sidebar-primary-foreground", p.on_accent),
        ("sidebar-accent", p.bg_hover),
        ("sidebar-accent-foreground", p.text_1),
        ("sidebar-border", p.border),
        ("sidebar-ring", p.accent),
    ] {
        theme.set_color(name, value.into());
    }
    theme.set_number("radius", RADIUS_MD);
    set_tokens(theme);
    set_color_scheme(if dark {
        Appearance::Dark
    } else {
        Appearance::Light
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewportTier {
    Wide,
    Medium,
    Compact,
}

impl ViewportTier {
    pub fn from_width(width: f32) -> Self {
        if width >= 1120.0 {
            Self::Wide
        } else if width >= 780.0 {
            Self::Medium
        } else {
            Self::Compact
        }
    }

    pub const fn grid_cols(self) -> usize {
        match self {
            Self::Wide => 3,
            Self::Medium => 2,
            Self::Compact => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Neutral,
    Blue,
    Green,
    Amber,
    Red,
}

impl Tone {
    /// The v3 accent uses the existing blue tone.
    #[allow(non_upper_case_globals)]
    pub const Accent: Self = Self::Blue;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonVariant {
    Primary,
    Secondary,
    Soft,
    Danger,
    Ghost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressTone {
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    Running,
    Paused,
    Interrupted,
    Done,
}

fn ui_text(value: impl AsRef<str>, size: f32, weight: FontWeight, ink: Color) -> Text {
    text(value.as_ref().to_owned())
        .text_size(px(size))
        .line_height(LineHeight::Multiple(1.5))
        .font_weight(weight)
        .text_color(ink)
}

pub fn apple_tile(p: UiPalette) -> View {
    view()
        .flex_col()
        .gap(px(10.0))
        .p(px(16.0))
        .rounded(px(14.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .shadow([raised_pill_for(2.0, p.is_dark())])
}

pub fn obsidian_stage(p: UiPalette) -> View {
    view()
        .flex_col()
        .rounded(px(12.0))
        .bg(p.terminal_bg)
        .border_1()
        .border_color(p.terminal_border)
        .p(px(12.0))
}

pub fn lens_section_head(title: &'static str, hint: Option<&'static str>, p: UiPalette) -> View {
    let mut row = view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(
            text(title)
                .text_size(px(13.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_1),
        );
    if let Some(hint) = hint {
        row = row.child(
            text(hint)
                .text_size(px(11.5))
                .text_color(p.text_3),
        );
    }
    row
}

pub fn card(p: UiPalette) -> View {
    view()
        .flex_col()
        .gap(px(13.0))
        .p(px(16.0))
        .rounded(px(RADIUS_MD))
        .border_1()
        .border_color(p.border)
        .bg(p.bg_card)
        .text_color(p.text_1)
        .text_size(px(13.5))
        .line_height(LineHeight::Multiple(1.5))
}

pub fn surface_box(p: UiPalette) -> View {
    view()
        .flex_col()
        .gap(px(6.0))
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(8.0))
        .bg(p.bg_subtle)
        .text_color(p.text_1)
        .text_size(px(13.5))
        .line_height(LineHeight::Multiple(1.5))
}

pub fn section_header(title: impl AsRef<str>, subtitle: Option<&str>, p: UiPalette) -> View {
    view()
        .flex_row()
        .flex_wrap()
        .items_baseline()
        .justify_between()
        .gap(px(10.0))
        .child(ui_text(title, 13.0, FontWeight::SEMIBOLD, p.text_1))
        .child(subtitle.map(|line| ui_text(line, 12.0, FontWeight::NORMAL, p.text_3)))
}

pub fn badge(label: impl AsRef<str>, tone: Tone, p: UiPalette) -> View {
    let (bg, border, ink) = match tone {
        Tone::Neutral => (p.bg_subtle, p.border, p.text_2),
        Tone::Blue => (p.accent_soft, p.accent_border, p.accent),
        Tone::Green => (p.green_soft, p.green_border, p.green),
        Tone::Amber => (p.amber_soft, p.amber_border, p.amber),
        Tone::Red => (p.red_soft, p.red_border, p.red),
    };
    view()
        .self_start()
        .px(px(7.0))
        .py(px(1.0))
        .rounded_full()
        .border_1()
        .border_color(border)
        .bg(bg)
        .child(ui_text(label, 11.0, FontWeight::MEDIUM, ink))
}

pub fn status_dot(tone: Option<Tone>, p: UiPalette) -> View {
    let fill = match tone {
        None | Some(Tone::Neutral) => p.dot_offline,
        Some(Tone::Blue) => p.accent,
        Some(Tone::Green) => p.green,
        Some(Tone::Amber) => p.amber,
        Some(Tone::Red) => p.red,
    };
    view().size(px(8.0)).flex_shrink_0().rounded_full().bg(fill)
}

pub fn inline_note(message: impl AsRef<str>, tone: Tone, p: UiPalette) -> View {
    let (bg, border, ink) = match tone {
        Tone::Neutral => (p.bg_canvas, p.border, p.text_2),
        Tone::Blue => (p.accent_soft, p.accent_border, p.note_blue_ink),
        Tone::Green => (p.green_soft, p.green_border, p.green_ink),
        Tone::Amber => (p.amber_soft, p.amber_border, p.amber_ink),
        Tone::Red => (p.red_soft, p.red_border, p.red_ink),
    };
    view()
        .px(px(14.0))
        .py(px(11.0))
        .rounded(px(9.0))
        .border_1()
        .border_color(border)
        .bg(bg)
        .child(
            ui_text(message, 12.5, FontWeight::NORMAL, ink).line_height(LineHeight::Multiple(1.55)),
        )
}

pub fn empty_state(title: impl AsRef<str>, detail: impl AsRef<str>, p: UiPalette) -> View {
    view()
        .w_full()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(4.0))
        .px(px(20.0))
        .py(px(28.0))
        .child(ui_text(title, 14.5, FontWeight::SEMIBOLD, p.text_1).text_center())
        .child(ui_text(detail, 12.5, FontWeight::NORMAL, p.text_2).text_center())
}

pub(super) const fn touch_height(android: bool, desktop: f32) -> f32 {
    if android && desktop < 48.0 {
        48.0
    } else {
        desktop
    }
}

pub(super) const fn control_height(desktop: f32) -> f32 {
    touch_height(cfg!(target_os = "android"), desktop)
}

#[cfg(any(target_os = "android", test))]
pub(super) const fn compact_android(android: bool, width: f32) -> bool {
    android && width < 600.0
}

fn action(
    label: impl IntoReactive<Option<SharedString>>,
    variant: ButtonVariant,
    enabled: bool,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> ButtonElement {
    let none = Color::TRANSPARENT;
    let ((bg, border, ink), (hover_bg, hover_border, hover_ink)) = match variant {
        ButtonVariant::Primary => (
            (p.accent, none, p.on_accent),
            (p.accent_hover, none, p.on_accent),
        ),
        ButtonVariant::Secondary => (
            (p.bg_card, p.border_strong, p.text_1),
            (p.bg_subtle, p.border_strong, p.text_1),
        ),
        ButtonVariant::Soft => (
            (p.bg_subtle, p.border, p.text_1),
            (p.accent_soft, p.accent_border_strong, p.accent),
        ),
        ButtonVariant::Danger => (
            (p.red_soft, p.red_border, p.red),
            (p.red_hover, p.red_border, p.red),
        ),
        ButtonVariant::Ghost => ((none, none, p.text_2), (p.bg_hover, none, p.text_1)),
    };
    button()
        .accessibility_label(label.into_reactive())
        .disabled(!enabled)
        .on_press(move || {
            if enabled {
                on_press();
            }
        })
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .h(px(control_height(34.0)))
        .rounded(px(8.0))
        .text_size(px(13.0))
        .font_weight(FontWeight::MEDIUM)
        .bg(bg)
        .text_color(ink)
        .when(!border.is_transparent(), |button| {
            button.border_1().border_color(border)
        })
        .when(enabled, |button| {
            button
                .hover(|style| {
                    style
                        .bg(hover_bg)
                        .border_color(hover_border)
                        .text_color(hover_ink)
                })
                .active(|style| style.opacity(0.85))
        })
        .focus_visible(|style| style.outline(px(2.0)).outline_color(p.accent))
        .disabled_style(|style| style.opacity(0.45))
}

/// A real button with one plain text child; its UIA Name is the unmodified label.
pub fn action_button(
    label: impl AsRef<str>,
    variant: ButtonVariant,
    enabled: bool,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> ButtonElement {
    let label = SharedString::from(label.as_ref().to_owned());
    action(Some(label.clone()), variant, enabled, on_press, p)
        .px(px(14.0))
        .child(text(label))
}

pub fn action_button_sm(
    label: impl AsRef<str>,
    variant: ButtonVariant,
    p: UiPalette,
    on_press: impl Fn() + 'static,
) -> ButtonElement {
    action_button(label, variant, true, on_press, p)
        .h(px(control_height(29.0)))
        .px(px(11.0))
        .text_size(px(12.5))
        .rounded(px(RADIUS_SM))
}

pub fn action_button_sm_disabled(
    label: impl AsRef<str>,
    variant: ButtonVariant,
    p: UiPalette,
) -> ButtonElement {
    action_button(label, variant, false, || {}, p)
        .h(px(control_height(29.0)))
        .px(px(11.0))
        .text_size(px(12.5))
        .rounded(px(RADIUS_SM))
}

pub fn action_button_xs(
    label: impl AsRef<str>,
    variant: ButtonVariant,
    p: UiPalette,
    on_press: impl Fn() + 'static,
) -> ButtonElement {
    action_button(label, variant, true, on_press, p)
        .h(px(control_height(25.0)))
        .px(px(8.0))
        .text_size(px(11.5))
        .rounded(px(RADIUS_SM))
}

pub fn link_button(
    label: impl Into<String>,
    color: Color,
    p: UiPalette,
    on_press: impl Fn() + 'static,
) -> ButtonElement {
    let label = SharedString::from(label.into());
    button()
        .accessibility_label(Some(label.clone()))
        .on_press(on_press)
        .items_center()
        .justify_center()
        .h(px(control_height(24.0)))
        .px(px(4.0))
        .rounded(px(RADIUS_SM))
        .text_size(px(12.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(color)
        .hover(|style| style.bg(p.bg_hover))
        .focus_visible(|style| style.outline(px(2.0)).outline_color(p.accent))
        .child(text(label))
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
pub fn chip_toggle_button(
    label: impl Into<String>,
    selected: bool,
    disabled: bool,
    p: UiPalette,
    on_press: impl Fn() + 'static,
) -> ButtonElement {
    let label = SharedString::from(label.into());
    reactive_chip_toggle_button(
        move || label.clone(),
        move || selected,
        disabled,
        p,
        on_press,
    )
}

#[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
pub fn reactive_chip_toggle_button(
    label: impl Fn() -> SharedString + 'static,
    selected: impl Fn() -> bool + Copy + 'static,
    disabled: bool,
    p: UiPalette,
    on_press: impl Fn() + 'static,
) -> ButtonElement {
    let label = computed(label);
    button()
        .accessibility_label(move || Some(label.get()))
        .selected(selected)
        .disabled(disabled)
        .on_press(move || {
            if !disabled {
                on_press();
            }
        })
        .items_center()
        .justify_center()
        .h(px(control_height(27.0)))
        .px(px(9.0))
        .rounded_full()
        .border_1()
        .border_color(p.border)
        .bg(p.bg_card)
        .text_color(p.text_2)
        .text_size(px(12.0))
        .font_weight(FontWeight::MEDIUM)
        .selected_style(move |style| {
            style
                .border_color(p.accent)
                .bg(p.accent_soft)
                .text_color(p.accent)
                .font_weight(FontWeight::SEMIBOLD)
        })
        .when(!disabled, |button| {
            button.hover(|style| {
                style.bg(move || {
                    if selected() {
                        p.accent_soft
                    } else {
                        p.bg_hover
                    }
                })
            })
        })
        .focus_visible(|style| style.outline(px(2.0)).outline_color(p.accent))
        .disabled_style(|style| style.opacity(0.45))
        .child(text(label))
}

/// Update both the visible and accessible names without replacing the button.
#[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
pub fn reactive_action_button(
    label: impl Fn() -> &'static str + Copy + 'static,
    variant: ButtonVariant,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> ButtonElement {
    action(
        move || Some(SharedString::from(label())),
        variant,
        true,
        on_press,
        p,
    )
    .px(px(14.0))
    .child(text(label))
}

pub(super) fn copy_local_only_secret(secret: &str) -> Result<(), &'static str> {
    #[cfg(all(windows, feature = "host-runtime"))]
    return miocube_native::windows_clipboard::copy_local_only_secret_text(secret)
        .map_err(|_| "无法安全复制到本机剪贴板，请重试。");

    #[cfg(target_os = "android")]
    return crate::android_bridge::write_secret_clipboard_text(secret)
        .then_some(())
        .ok_or("无法安全复制到本机剪贴板，请重试。");

    #[cfg(not(any(target_os = "android", all(windows, feature = "host-runtime"))))]
    {
        let _ = element::set_clipboard_text(secret.to_owned());
        Ok(())
    }
}

/// The button's native label supplies the UIA Name; the icon is decorative.
pub fn icon_action_button(
    icon: UiIcon,
    accessible_label: impl AsRef<str>,
    variant: ButtonVariant,
    enabled: bool,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> ButtonElement {
    let label = SharedString::from(accessible_label.as_ref().to_owned());
    action(Some(label), variant, enabled, on_press, p)
        .w(px(control_height(34.0)))
        .rounded(px(9.0))
        .flex_shrink_0()
        .child(icon_view(icon, 18.0, p.text_2).stroke_current())
}

pub(super) fn raised_pill(blur: f32) -> BoxShadow {
    raised_pill_for(blur, false)
}

pub(super) fn raised_pill_for(blur: f32, dark: bool) -> BoxShadow {
    BoxShadow {
        offset_y: px(1.0),
        blur: px(blur),
        color: if dark {
            Color::rgba(0, 0, 0, 96)
        } else {
            Color::rgba(15, 23, 42, 20)
        },
        ..BoxShadow::default()
    }
}

pub fn tab_button(
    label: impl AsRef<str>,
    active: bool,
    count: Option<usize>,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> ButtonElement {
    let label = SharedString::from(label.as_ref().to_owned());
    button()
        .when(cfg!(target_os = "android"), |button| {
            button.min_h(px(control_height(0.0)))
        })
        .accessibility_label(Some(label.clone()))
        .selected(active)
        .on_press(on_press)
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .px(px(9.0))
        .py(px(3.0))
        .rounded(px(5.0))
        .text_size(px(12.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(if active { p.accent } else { p.text_2 })
        .when(active, |button| {
            button
                .bg(p.bg_card)
                .shadow([raised_pill_for(2.0, p.is_dark())])
        })
        .when(!active, |button| {
            button.hover(|style| style.text_color(p.text_1))
        })
        .focus_visible(|style| style.outline(px(2.0)).outline_color(p.accent))
        .child(text(label))
        .child(count.filter(|&count| count > 0).map(|count| {
            view()
                .px(px(6.0))
                .rounded_full()
                .bg(p.accent_soft)
                .child(ui_text(
                    count.to_string(),
                    11.0,
                    FontWeight::SEMIBOLD,
                    p.accent,
                ))
        }))
}

pub fn segmented_bar(p: UiPalette) -> View {
    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(2.0))
        .p(px(2.0))
        .bg(p.bg_subtle)
        .border_1()
        .border_color(p.border)
        .rounded(px(8.0))
}

pub fn underline_tab_bar(_p: UiPalette) -> View {
    view().flex_row().flex_wrap().items_end().gap(px(20.0))
}

pub fn underline_tab_button(
    label: impl Into<String>,
    active: bool,
    badge_count: usize,
    p: UiPalette,
    on_press: impl Fn() + 'static,
) -> ButtonElement {
    let label = SharedString::from(label.into());
    button()
        .when(cfg!(target_os = "android"), |button| {
            button.min_h(px(control_height(0.0)))
        })
        .accessibility_label(Some(label.clone()))
        .selected(active)
        .on_press(on_press)
        .flex_col()
        .items_center()
        .pt(px(8.0))
        .px(px(2.0))
        .focus_visible(|style| style.outline(px(2.0)).outline_color(p.accent))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .text_size(px(13.0))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if active { p.accent } else { p.text_2 })
                .child(text(label))
                .child((badge_count > 0).then(|| {
                    view()
                        .rounded_full()
                        .px(px(6.0))
                        .bg(p.accent_soft)
                        .child(ui_text(
                            badge_count.to_string(),
                            11.0,
                            FontWeight::SEMIBOLD,
                            p.accent,
                        ))
                })),
        )
        .child(view().h(px(2.0)).w_full().mt(px(8.0)).bg(if active {
            p.accent
        } else {
            Color::TRANSPARENT
        }))
}

impl ProgressTone {
    pub fn fill(self, p: UiPalette) -> Color {
        match self {
            #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
            Self::Running => p.accent,
            Self::Paused => p.amber,
            Self::Interrupted => p.red,
            Self::Done => p.green,
        }
    }
}

pub fn progress_bar(ratio_0_to_1: f32, tone: ProgressTone, p: UiPalette) -> ProgressElement {
    let fill = tone.fill(p);
    progress()
        .value(ratio_0_to_1.clamp(0.0, 1.0) * 100.0)
        .track_style(|style| {
            style
                .h(px(5.0))
                .rounded_full()
                .overflow_hidden()
                .bg(p.progress_track)
        })
        .indicator_style(|style| style.h_full().rounded_full().bg(fill))
        .w_full()
}

pub fn kv_row(label: impl AsRef<str>, value: impl AsRef<str>, p: UiPalette) -> View {
    view()
        .flex_row()
        .items_baseline()
        .justify_between()
        .gap(px(12.0))
        .px(px(0.0))
        .py(px(8.0))
        .child(ui_text(label, 11.5, FontWeight::NORMAL, p.text_3))
        .child(ui_text(value, 13.0, FontWeight::SEMIBOLD, p.text_1).text_right())
}

pub fn page_header(
    title: impl Into<String>,
    subtitle: Option<String>,
    right: Option<View>,
    p: UiPalette,
) -> View {
    view()
        .flex_shrink_0()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .px(px(24.0))
        .py(px(14.0))
        .bg(p.bg_card)
        .border_b_1()
        .border_color(p.border)
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_baseline()
                .gap(px(10.0))
                .child(ui_text(title.into(), 17.5, FontWeight::SEMIBOLD, p.text_1))
                .child(subtitle.map(|sub| ui_text(sub, 12.5, FontWeight::NORMAL, p.text_3))),
        )
        .child(right)
}

pub fn row_list(p: UiPalette) -> View {
    view()
        .flex_col()
        .w_full()
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .rounded(px(RADIUS_MD))
        .overflow_hidden()
}

pub fn row_item(p: UiPalette, has_bottom_border: bool) -> View {
    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .px(px(16.0))
        .py(px(12.0))
        .when(has_bottom_border, |row| {
            row.border_b_1().border_color(p.border)
        })
}

pub fn row_sub_item(p: UiPalette, has_bottom_border: bool) -> View {
    row_item(p, has_bottom_border)
        .gap(px(10.0))
        .pl(px(36.0))
        .pr(px(16.0))
        .py(px(10.0))
        .bg(p.bg_canvas)
}

pub fn row_kv(
    label: impl Into<String>,
    value: impl Into<String>,
    has_bottom_border: bool,
    p: UiPalette,
) -> View {
    row_item(p, has_bottom_border)
        .py(px(10.0))
        .child(ui_text(label.into(), 12.5, FontWeight::NORMAL, p.text_2))
        .child(ui_text(value.into(), 12.5, FontWeight::NORMAL, p.text_1).text_right())
}

pub fn kv_grid(p: UiPalette) -> View {
    view()
        .flex_row()
        .flex_wrap()
        .gap(px(12.0))
        .px(px(16.0))
        .py(px(12.0))
        .bg(p.bg_canvas)
        .border_1()
        .border_color(p.border)
        .rounded(px(RADIUS_MD))
}

pub fn kv_grid_cell(
    label: impl Into<String>,
    value: impl Into<String>,
    sub: Option<String>,
    p: UiPalette,
) -> View {
    view()
        .flex_col()
        .flex_1()
        .min_w(px(130.0))
        .gap(px(2.0))
        .child(
            ui_text(
                label.into().to_uppercase(),
                11.0,
                FontWeight::MEDIUM,
                p.text_3,
            )
            .letter_spacing(px(0.4)),
        )
        .child(ui_text(value.into(), 13.5, FontWeight::SEMIBOLD, p.text_1))
        .child(sub.map(|line| ui_text(line, 11.5, FontWeight::NORMAL, p.text_2)))
}

pub fn knock_bar(tone: Tone, p: UiPalette) -> View {
    let (bg, border) = match tone {
        Tone::Accent => (p.accent_soft, p.accent_border),
        Tone::Amber => (p.amber_soft, p.amber_border),
        Tone::Neutral => (p.bg_subtle, p.border),
        Tone::Green => (p.green_soft, p.green_border),
        Tone::Red => (p.red_soft, p.red_border),
    };
    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .px(px(14.0))
        .py(px(10.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .rounded(px(RADIUS_MD))
}

pub fn section_block_header(title: impl Into<String>, p: UiPalette) -> View {
    view().mt(px(4.0)).child(
        ui_text(
            title.into().to_uppercase(),
            11.5,
            FontWeight::SEMIBOLD,
            p.text_3,
        )
        .letter_spacing(px(0.4)),
    )
}

/// A single modal shell. Add content with `child`; keep the shell mounted
/// while replacing a flow's body through an NSH dynamic region.
pub struct ModalBackdropCard {
    compact: bool,
    modal: Dialog,
    backdrop: View,
    panel: View,
    body: View,
}

impl ModalBackdropCard {
    pub fn child<M>(mut self, child: impl IntoChild<M>) -> Self {
        self.body = self.body.child(child);
        self
    }
}

impl IntoElement for ModalBackdropCard {
    fn into_element(self) -> AnyElement {
        self.modal
            .child(
                view()
                    .size_full()
                    .items_center()
                    .when(self.compact, |view| view.justify_end())
                    .when(!self.compact, |view| view.justify_center().p(px(16.0)))
                    .child(self.backdrop)
                    .child(
                        self.panel
                            .child(scroll().min_h(px(0.0)).flex_shrink(1.0).child(self.body)),
                    ),
            )
            .into_element()
    }
}

pub fn modal_backdrop_card(
    title: impl AsRef<str>,
    on_close: impl Fn() + 'static,
    p: UiPalette,
) -> ModalBackdropCard {
    let title = title.as_ref().to_owned();
    let on_close = Rc::new(on_close);
    let cancel = on_close.clone();
    let backdrop_press = on_close.clone();
    // Choose the geometry on open. Resizing must not recreate active form fields.
    let compact = element::untracked(|| ViewportTier::from_width(element::window().width.0))
        == ViewportTier::Compact;
    let dark = p.is_dark();
    let scrim_color = if dark {
        Color::rgba(0, 0, 0, 148)
    } else {
        Color::rgba(15, 23, 42, 92)
    };
    let panel_shadow = if dark {
        Color::rgba(0, 0, 0, 140)
    } else {
        Color::rgba(15, 23, 42, 56)
    };
    ModalBackdropCard {
        compact,
        modal: dialog()
            .label(title.clone())
            .animation(ModalAnimation::None)
            .on_cancel(move || cancel()),
        backdrop: view()
            .absolute()
            .inset_0()
            .bg(scrim_color)
            .focusable(false)
            .accessible(false)
            .on_press(move || backdrop_press()),
        panel: view()
            .when(compact, |panel| {
                panel.w_full().max_h(relative(0.84)).rounded_t(px(18.0))
            })
            .when(!compact, |panel| {
                panel.w(px(480.0)).max_h(relative(0.88)).rounded(px(12.0))
            })
            .max_w(relative(1.0))
            .flex_col()
            .border_1()
            .border_color(p.border_strong)
            .bg(p.bg_elevated)
            .overflow_hidden()
            .shadow([BoxShadow {
                offset_y: px(24.0),
                blur: px(60.0),
                color: panel_shadow,
                ..BoxShadow::default()
            }])
            .child(
                view()
                    .flex_row()
                    .flex_shrink_0()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .px(px(20.0))
                    .py(px(15.0))
                    .border_b_1()
                    .border_b_color(p.border)
                    .child(ui_text(title, 14.5, FontWeight::SEMIBOLD, p.text_1))
                    .child(icon_action_button(
                        UiIcon::Close,
                        "关闭",
                        ButtonVariant::Ghost,
                        true,
                        move || on_close(),
                        p,
                    )),
            ),
        body: view().flex_col().gap(px(10.0)).px(px(20.0)).py(px(18.0)),
    }
}

/// Apple-style centered Sheet with paper-canvas body (`#F5F5F7`), customizable desktop width
/// (`480.0` standard, `620.0` diagnostics, `860.0` desk mat), and optional `‹ Back` subpage button.
pub fn apple_sheet(
    title: impl AsRef<str>,
    desktop_width: f32,
    back: Option<(String, Rc<dyn Fn()>)>,
    on_close: impl Fn() + 'static,
    p: UiPalette,
) -> ModalBackdropCard {
    let title = title.as_ref().to_owned();
    let on_close = Rc::new(on_close);
    let cancel = on_close.clone();
    let backdrop_press = on_close.clone();
    let compact = element::untracked(|| ViewportTier::from_width(element::window().width.0))
        == ViewportTier::Compact;

    let mut head_left = view().flex_row().items_center().gap(px(8.0));
    if let Some((back_label, on_back)) = back {
        head_left = head_left.child(
            button()
                .accessibility_label(Some(SharedString::from(format!("返回 {back_label}"))))
                .flex_row()
                .items_center()
                .gap(px(2.0))
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(8.0))
                .hover(|s| s.bg(p.bg_hover))
                .on_press(move || on_back())
                .child(ui_text(format!("‹ {back_label}"), 13.5, FontWeight::MEDIUM, p.accent)),
        );
    }
    head_left = head_left.child(ui_text(title.clone(), 15.0, FontWeight::SEMIBOLD, p.text_1));

    let dark = p.is_dark();
    let scrim_color = if dark {
        Color::rgba(0, 0, 0, 148)
    } else {
        Color::rgba(15, 23, 42, 92)
    };
    let panel_shadow = if dark {
        Color::rgba(0, 0, 0, 150)
    } else {
        Color::rgba(15, 23, 42, 64)
    };
    ModalBackdropCard {
        compact,
        modal: dialog()
            .label(title)
            .animation(ModalAnimation::None)
            .on_cancel(move || cancel()),
        backdrop: view()
            .absolute()
            .inset_0()
            .bg(scrim_color)
            .focusable(false)
            .accessible(false)
            .on_press(move || backdrop_press()),
        panel: view()
            .when(compact, |panel| {
                panel.w_full().max_h(relative(0.88)).rounded_t(px(18.0))
            })
            .when(!compact, |panel| {
                panel
                    .w(px(desktop_width))
                    .max_h(relative(0.88))
                    .rounded(px(18.0))
            })
            .max_w(relative(0.96))
            .flex_col()
            .border_1()
            .border_color(p.border_strong)
            .bg(p.bg_elevated)
            .overflow_hidden()
            .shadow([BoxShadow {
                offset_y: px(24.0),
                blur: px(60.0),
                color: panel_shadow,
                ..BoxShadow::default()
            }])
            .child(
                view()
                    .flex_row()
                    .flex_shrink_0()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .px(px(18.0))
                    .py(px(13.0))
                    .bg(p.bg_elevated)
                    .border_b_1()
                    .border_b_color(p.border)
                    .child(head_left)
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from("关闭")))
                            .size(px(28.0))
                            .rounded_full()
                            .bg(p.bg_subtle)
                            .items_center()
                            .justify_center()
                            .hover(|s| s.bg(p.bg_hover))
                            .on_press(move || on_close())
                            .child(icon_view(UiIcon::Close, 13.0, p.text_2)),
                    ),
            ),
        body: view().flex_col().gap(px(12.0)).px(px(18.0)).py(px(16.0)),
    }
}

/// Windows 11 Fluent 2 native ContentDialog primitive:
/// 468px wide, 8px radius, 100% opaque `p.bg_elevated`, 1px border, dedicated
/// `p.bg_dialog_footer` action bar, and Fluent dismiss semantics (Escape / backdrop /
/// footer actions, without an Apple circular X button).
#[allow(dead_code)]
pub(crate) fn fluent_content_dialog(
    p: &UiPalette,
    title: impl Into<String>,
    body: AnyElement,
    footer: AnyElement,
    on_close: impl Fn() + 'static,
) -> AnyElement {
    fluent_content_dialog_sized(p, title, 468.0, body, footer, on_close)
}

#[allow(dead_code)]
pub(crate) fn fluent_content_dialog_sized(
    p: &UiPalette,
    title: impl Into<String>,
    width: f32,
    body: AnyElement,
    footer: AnyElement,
    on_close: impl Fn() + 'static,
) -> AnyElement {
    let p = *p;
    let title = title.into();
    let on_close = Rc::new(on_close);
    let cancel = on_close.clone();
    let backdrop_press = on_close;

    dialog()
        .label(title.clone())
        .animation(ModalAnimation::None)
        .on_cancel(move || cancel())
        .child(
            view()
                .size_full()
                .items_center()
                .justify_center()
                .p(px(16.0))
                .child(
                    view()
                        .absolute()
                        .inset_0()
                        .bg(crate::theme_v4::fluent_dialog_scrim_bg(p))
                        .focusable(false)
                        .accessible(false)
                        .on_press(move || backdrop_press()),
                )
                .child(
                    view()
                        .w(px(width))
                        .max_w(relative(0.96))
                        .max_h(relative(0.88))
                        .flex_col()
                        .rounded(px(8.0))
                        .bg(p.bg_elevated)
                        .border_1()
                        .border_color(p.border_strong)
                        .overflow_hidden()
                        .shadow([BoxShadow {
                            offset_y: px(24.0),
                            blur: px(60.0),
                            color: crate::theme_v4::fluent_dialog_shadow(p),
                            ..BoxShadow::default()
                        }])
                        .child(
                            view()
                                .w_full()
                                .flex_shrink_0()
                                .px(px(24.0))
                                .pt(px(20.0))
                                .pb(px(12.0))
                                .child(ui_text(title, 18.0, FontWeight::SEMIBOLD, p.text_1)),
                        )
                        .child(
                            scroll().min_h(px(0.0)).flex_shrink(1.0).child(
                                view()
                                    .flex_col()
                                    .gap(px(12.0))
                                    .px(px(24.0))
                                    .pb(px(20.0))
                                    .child(body),
                            ),
                        )
                        .child(
                            view()
                                .w_full()
                                .flex_shrink_0()
                                .px(px(24.0))
                                .py(px(16.0))
                                .bg(p.bg_dialog_footer)
                                .border_t_1()
                                .border_t_color(p.border)
                                .child(footer),
                        ),
                ),
        )
        .into_element()
}

/// Android Material 3 native ModalBottomSheet primitive:
/// 28dp top corners, centered 32x4dp drag handle, 100% opaque `p.bg_elevated` surface,
/// full-screen dark scrim, and bottom `pb_safe_area` navigation-bar inset clearance.
#[allow(dead_code)]
pub(crate) fn m3_bottom_sheet(
    p: &UiPalette,
    title: Option<String>,
    body: AnyElement,
    on_close: impl Fn() + 'static,
) -> AnyElement {
    let on_close = Rc::new(on_close);
    let backdrop = on_close.clone();
    let cancel = on_close;
    m3_bottom_sheet_with_cancel(p, title, body, move || backdrop(), move || cancel())
}

/// Variant of [`m3_bottom_sheet`] with separate backdrop-dismiss and system-back (`on_cancel`)
/// callbacks, plus a per-mount re-entry guard so rapid backdrop clicks or simultaneous
/// `on_cancel` / `on_back_press` signals never double-consume a single sheet instance.
#[allow(dead_code)]
pub(crate) fn m3_bottom_sheet_with_cancel(
    p: &UiPalette,
    title: Option<String>,
    body: AnyElement,
    on_backdrop_close: impl Fn() + 'static,
    on_cancel: impl Fn() + 'static,
) -> AnyElement {
    let p = *p;
    let dismissed = Rc::new(Cell::new(false));
    let cancel_dismissed = dismissed.clone();
    let backdrop_dismissed = dismissed;
    let header_title = title.filter(|t| !t.trim().is_empty());
    let a11y_label = header_title
        .clone()
        .unwrap_or_else(|| "底部面板".to_owned());

    let mut panel = view()
        .w_full()
        .max_w(px(560.0))
        .max_h(relative(0.88))
        .rounded_t(px(28.0))
        .bg(p.bg_elevated)
        .border_t_1()
        .border_t_color(p.border)
        .overflow_hidden()
        .flex_col()
        .pb_safe_area()
        .child(
            view()
                .w_full()
                .flex_shrink_0()
                .pt(px(12.0))
                .pb(px(8.0))
                .items_center()
                .child(
                    view()
                        .w(px(32.0))
                        .h(px(4.0))
                        .rounded_full()
                        .bg(p.border_strong),
                ),
        );

    if let Some(title_text) = header_title {
        panel = panel.child(
            view()
                .w_full()
                .flex_shrink_0()
                .px(px(20.0))
                .pt(px(4.0))
                .pb(px(12.0))
                .child(ui_text(title_text, 18.0, FontWeight::SEMIBOLD, p.text_1)),
        );
    }

    dialog()
        .label(a11y_label)
        .animation(ModalAnimation::None)
        .on_cancel(move || {
            if !cancel_dismissed.replace(true) {
                on_cancel();
            }
        })
        .child(
            view()
                .size_full()
                .flex_col()
                .items_center()
                .justify_end()
                .child(
                    view()
                        .absolute()
                        .inset_0()
                        .bg(crate::theme_v4::m3_bottom_sheet_scrim_bg())
                        .focusable(false)
                        .accessible(false)
                        .on_press(move || {
                            if !backdrop_dismissed.replace(true) {
                                on_backdrop_close();
                            }
                        }),
                )
                .child(
                    panel.child(
                        scroll().min_h(px(0.0)).flex_shrink(1.0).child(
                            view()
                                .flex_col()
                                .gap(px(12.0))
                                .px(px(20.0))
                                .pb(px(16.0))
                                .child(body),
                        ),
                    ),
                ),
        )
        .into_element()
}

/// Standard 40x24 Apple iOS Switch (adaptive light/dark track and knob).
pub fn ios_switch(
    label: Option<SharedString>,
    checked: impl Fn() -> bool + 'static,
    disabled: bool,
    blue: bool,
    on_toggle: impl Fn(bool) + 'static,
    p: UiPalette,
) -> AnyElement {
    let checked = Rc::new(checked);
    let checked_bg = checked.clone();
    let checked_knob_pos = checked.clone();
    let checked_knob_bg = checked.clone();
    let checked_press = checked.clone();
    let dark = p.is_dark();
    let on_color = if blue { p.accent } else { p.green };
    let off_color = p.progress_track;
    let knob_on = if blue {
        p.on_accent
    } else if dark {
        Color::rgba(14, 20, 27, 255)
    } else {
        Color::rgba(255, 255, 255, 255)
    };
    let knob_off = if dark {
        Color::rgba(232, 234, 238, 255)
    } else {
        Color::rgba(255, 255, 255, 255)
    };
    let knob_shadow = if dark {
        Color::rgba(0, 0, 0, 110)
    } else {
        Color::rgba(0, 0, 0, 42)
    };
    let mut btn = button()
        .w(px(40.0))
        .h(px(24.0))
        .p(px(2.0))
        .rounded_full()
        .flex_row()
        .items_center()
        .bg(move || if checked_bg() { on_color } else { off_color })
        .disabled(disabled)
        .on_press(move || {
            if !disabled {
                on_toggle(!checked_press());
            }
        });
    if let Some(a11y) = label {
        btn = btn.accessibility_label(Some(a11y));
    }
    btn.child(
        view()
            .size(px(20.0))
            .rounded_full()
            .bg(move || if checked_knob_bg() { knob_on } else { knob_off })
            .ml(move || px(if checked_knob_pos() { 16.0 } else { 0.0 }))
            .shadow([BoxShadow {
                offset_y: px(1.0),
                blur: px(3.0),
                color: knob_shadow,
                ..BoxShadow::default()
            }]),
    )
    .into_element()
}

/// Windows 11 Fluent 2 ToggleSwitch (40x20 capsule track, 12px thumb, optional "开"/"关" label).
#[allow(dead_code)]
pub fn fluent_toggle_switch(
    enabled: bool,
    show_label: bool,
    p: UiPalette,
    on_toggle: impl Fn(bool) + 'static,
) -> AnyElement {
    let track = button()
        .accessibility_label(Some(SharedString::from(if enabled {
            "已开启"
        } else {
            "已关闭"
        })))
        .w(px(40.0))
        .h(px(20.0))
        .px(px(3.0))
        .rounded_full()
        .flex_row()
        .items_center()
        .border_1()
        .border_color(if enabled {
            p.accent
        } else {
            p.switch_off_border
        })
        .bg(if enabled {
            p.accent
        } else {
            Color::TRANSPARENT
        })
        .hover(move |s| {
            s.bg(if enabled {
                p.accent_hover
            } else {
                p.bg_hover
            })
        })
        .focus_visible(|s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(move || on_toggle(!enabled))
        .child(
            view()
                .size(px(12.0))
                .rounded_full()
                .bg(if enabled { p.on_accent } else { p.text_2 })
                .ml(px(if enabled { 20.0 } else { 0.0 })),
        );

    if show_label {
        view()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(track)
            .child(ui_text(
                if enabled { "开" } else { "关" },
                13.0,
                FontWeight::NORMAL,
                p.text_1,
            ))
            .into_element()
    } else {
        track.into_element()
    }
}

/// Android Material 3 Switch (52x32 track, 16px off / 24px on thumb).
#[allow(dead_code)]
pub fn m3_switch(
    enabled: bool,
    p: UiPalette,
    on_toggle: impl Fn(bool) + 'static,
) -> AnyElement {
    let thumb_size = if enabled { 24.0 } else { 16.0 };
    let pad_x = if enabled { 3.0 } else { 7.0 };
    button()
        .accessibility_label(Some(SharedString::from(if enabled {
            "已开启"
        } else {
            "已关闭"
        })))
        .w(px(52.0))
        .h(px(32.0))
        .px(px(pad_x))
        .rounded_full()
        .flex_row()
        .items_center()
        .border_1()
        .border_color(if enabled {
            p.accent
        } else {
            p.switch_off_border
        })
        .bg(if enabled { p.accent } else { p.bg_subtle })
        .hover(move |s| {
            s.bg(if enabled {
                p.accent_hover
            } else {
                p.bg_hover
            })
        })
        .focus_visible(|s| s.outline(px(2.0)).outline_color(p.accent))
        .on_press(move || on_toggle(!enabled))
        .child(
            view()
                .size(px(thumb_size))
                .rounded_full()
                .bg(if enabled { p.on_accent } else { p.text_2 })
                .ml(px(if enabled { 20.0 } else { 0.0 })),
        )
        .into_element()
}

/// Pure-white Inset Grouped card container (`#FFFFFF`, 14px radius, hairline border).
pub fn apple_group_card(p: UiPalette) -> View {
    view()
        .flex_col()
        .w_full()
        .rounded(px(14.0))
        .bg(p.bg_card)
        .border_1()
        .border_color(p.border)
        .overflow_hidden()
}

/// Inset Grouped list row inside `apple_group_card`.
pub fn apple_list_row(p: UiPalette, border_top: bool) -> View {
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .px(px(14.0))
        .py(px(11.0))
        .when(border_top, |v| v.border_t_1().border_t_color(p.border))
}

/// Apple-style rounded segmented control container.
pub fn apple_seg_bar(p: UiPalette) -> View {
    view()
        .flex_row()
        .items_center()
        .gap(px(2.0))
        .p(px(3.0))
        .rounded(px(10.0))
        .bg(p.bg_subtle)
        .border_1()
        .border_color(p.border)
}

pub fn apple_seg_item(
    label: impl AsRef<str>,
    active: bool,
    on_press: impl Fn() + 'static,
    p: UiPalette,
) -> AnyElement {
    let label = label.as_ref().to_owned();
    let dark = p.is_dark();
    button()
        .flex_1()
        .h(px(28.0))
        .px(px(10.0))
        .rounded(px(8.0))
        .items_center()
        .justify_center()
        .bg(if active { p.bg_card } else { Color::TRANSPARENT })
        .when(active, |b| b.shadow([raised_pill_for(2.0, dark)]))
        .when(!active, |b| b.hover(|s| s.bg(p.bg_hover)))
        .on_press(on_press)
        .child(ui_text(
            label,
            12.5,
            if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM },
            if active { p.text_1 } else { p.text_2 },
        ))
        .into_element()
}

pub fn short_node_id(id: &str) -> String {
    let mut chars = id.chars();
    let len = chars.clone().count();
    if len <= 14 {
        return id.to_owned();
    }
    let mut short = String::new();
    short.extend(chars.by_ref().take(6));
    short.push('…');
    short.extend(chars.skip(len - 12));
    short
}

pub fn grouped_node_id(id: &str) -> String {
    if id.chars().count() != 64 {
        return id.to_owned();
    }
    let mut grouped = String::with_capacity(id.len() + 3);
    for (index, ch) in id.chars().enumerate() {
        if index != 0 && index % 16 == 0 {
            grouped.push(' ');
        }
        grouped.push(ch);
    }
    grouped
}

pub fn password_strength_score(pw: &str) -> (u8, Tone) {
    // The prototype uses JavaScript string length and ASCII character classes.
    let len = pw.encode_utf16().count();
    let mut score = 0;
    if len >= 8 {
        score += 35;
    }
    if len >= 12 {
        score += 25;
    }
    if pw.bytes().any(|b| b.is_ascii_uppercase()) && pw.bytes().any(|b| b.is_ascii_lowercase()) {
        score += 20;
    }
    if pw
        .bytes()
        .any(|b| b.is_ascii_digit() || !b.is_ascii_alphanumeric())
    {
        score += 20;
    }
    let tone = if score < 45 {
        Tone::Red
    } else if score < 75 {
        Tone::Amber
    } else {
        Tone::Green
    };
    (score, tone)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewport_grid_changes_at_the_inclusive_breakpoints() {
        for (width, tier, cols) in [
            (779.9, ViewportTier::Compact, 1),
            (780.0, ViewportTier::Medium, 2),
            (1119.9, ViewportTier::Medium, 2),
            (1120.0, ViewportTier::Wide, 3),
        ] {
            assert_eq!(ViewportTier::from_width(width), tier);
            assert_eq!(tier.grid_cols(), cols);
        }
    }

    #[test]
    fn short_ids_keep_small_ids_and_use_whole_characters() {
        assert_eq!(short_node_id(""), "");
        assert_eq!(short_node_id("0123456789abcd"), "0123456789abcd");
        assert_eq!(short_node_id("0123456789abcde"), "012345…9abcde");
        assert_eq!(
            short_node_id("一二三四五六七八九十甲乙丙丁戊"),
            "一二三四五六…十甲乙丙丁戊"
        );
    }

    #[test]
    fn full_ids_are_grouped_without_changing_their_content() {
        let id = "0123456789abcdef".repeat(4);
        assert_eq!(
            grouped_node_id(&id),
            "0123456789abcdef 0123456789abcdef 0123456789abcdef 0123456789abcdef",
        );
        assert_eq!(grouped_node_id("unknown"), "unknown");
        assert_eq!(grouped_node_id(&id[..63]), &id[..63]);
    }

    #[test]
    fn strength_matches_each_bonus_and_tone() {
        for (pw, score, tone) in [
            ("", 0, Tone::Red),
            ("abcdefg", 0, Tone::Red),
            ("abcdefgh", 35, Tone::Red),
            ("abcdefghijkl", 60, Tone::Amber),
            ("Abcdefgh", 55, Tone::Amber),
            ("abcdefg7", 55, Tone::Amber),
            ("abcdefg!", 55, Tone::Amber),
            ("Abcdefg7", 75, Tone::Green),
            ("Abcdefghijk7", 100, Tone::Green),
            ("😀😀😀😀", 55, Tone::Amber),
        ] {
            assert_eq!(password_strength_score(pw), (score, tone), "{pw}");
        }
    }

    #[test]
    fn palette_is_dark_distinguishes_light_and_dark_surfaces() {
        assert!(!UiPalette::light().is_dark());
        assert!(UiPalette::dark().is_dark());
    }
}

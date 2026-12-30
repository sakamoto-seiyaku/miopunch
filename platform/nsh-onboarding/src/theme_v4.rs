//! Cross-platform appearance mode, accent presets, and platform skin resolution.

use nsh_core::{Color, prelude::Styled};

pub use crate::ui_kit::HostTonePalette;
use crate::ui_kit::UiPalette;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AppearanceMode {
    #[default]
    System,
    Light,
    Dark,
}

impl AppearanceMode {
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "system" => Some(Self::System),
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "跟随系统",
            Self::Light => "浅色",
            Self::Dark => "暗色",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AccentPreset {
    #[default]
    Blue,
    Indigo,
    Teal,
    Green,
    Amber,
    Coral,
}

impl AccentPreset {
    pub const ALL: [Self; 6] = [
        Self::Blue,
        Self::Indigo,
        Self::Teal,
        Self::Green,
        Self::Amber,
        Self::Coral,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Blue => "blue",
            Self::Indigo => "indigo",
            Self::Teal => "teal",
            Self::Green => "green",
            Self::Amber => "amber",
            Self::Coral => "coral",
        }
    }

    pub fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "blue" => Some(Self::Blue),
            "indigo" => Some(Self::Indigo),
            "teal" => Some(Self::Teal),
            "green" => Some(Self::Green),
            "amber" => Some(Self::Amber),
            "coral" => Some(Self::Coral),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Blue => "经典蓝",
            Self::Indigo => "靛紫",
            Self::Teal => "青碧",
            Self::Green => "翠绿",
            Self::Amber => "琥珀",
            Self::Coral => "珊瑚",
        }
    }

    pub const fn preview_rgb(self) -> u32 {
        match self {
            Self::Blue => 0x007aff,
            Self::Indigo => 0x5856d6,
            Self::Teal => 0x008b94,
            Self::Green => 0x248a3d,
            Self::Amber => 0xc96f00,
            Self::Coral => 0xd9383a,
        }
    }

    /// Platform-tuned accent color in `0xRRGGBB` for light or dark mode.
    pub const fn resolved_rgb(self, skin: PlatformSkin, dark: bool) -> u32 {
        match (self, skin, dark) {
            // Classic Blue (skin-specific flagship shades)
            (Self::Blue, PlatformSkin::FluentWin11, false) => 0x0067c0,
            (Self::Blue, PlatformSkin::FluentWin11, true) => 0x60cdff,
            (Self::Blue, PlatformSkin::Material3Android, false) => 0x0b57d0,
            (Self::Blue, PlatformSkin::Material3Android, true) => 0xa8c7fa,
            (Self::Blue, PlatformSkin::AppleDesktop, false) => 0x0066d6,
            (Self::Blue, PlatformSkin::AppleDesktop, true) => 0x5ac8fa,

            // Indigo
            (Self::Indigo, _, false) => 0x4f46e5,
            (Self::Indigo, _, true) => 0xa5b4fc,

            // Teal
            (Self::Teal, _, false) => 0x007982,
            (Self::Teal, _, true) => 0x5de6f4,

            // Green
            (Self::Green, _, false) => 0x1e7e34,
            (Self::Green, _, true) => 0x30d158,

            // Amber
            (Self::Amber, _, false) => 0xa85500,
            (Self::Amber, _, true) => 0xffb340,

            // Coral
            (Self::Coral, _, false) => 0xc92a37,
            (Self::Coral, _, true) => 0xff8a80,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformSkin {
    FluentWin11,
    Material3Android,
    AppleDesktop,
}

impl PlatformSkin {
    pub const fn current() -> Self {
        #[cfg(windows)]
        {
            Self::FluentWin11
        }
        #[cfg(target_os = "android")]
        {
            Self::Material3Android
        }
        #[cfg(not(any(windows, target_os = "android")))]
        {
            Self::AppleDesktop
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemeConfig {
    pub appearance: AppearanceMode,
    pub accent: AccentPreset,
    pub use_dynamic_system_accent: bool,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self::default_for(PlatformSkin::current())
    }
}

impl ThemeConfig {
    pub const fn default_for(skin: PlatformSkin) -> Self {
        Self {
            appearance: AppearanceMode::System,
            accent: AccentPreset::Blue,
            use_dynamic_system_accent: matches!(skin, PlatformSkin::Material3Android),
        }
    }

    pub fn resolve_palette(
        self,
        skin: PlatformSkin,
        system_dark: bool,
        system_accent_rgb: Option<u32>,
    ) -> (bool, UiPalette) {
        let dark = match self.appearance {
            AppearanceMode::System => system_dark,
            AppearanceMode::Light => false,
            AppearanceMode::Dark => true,
        };
        let accent_rgb = if self.use_dynamic_system_accent {
            if let Some(raw_rgb) = system_accent_rgb {
                normalize_dynamic_accent(raw_rgb & 0x00ff_ffff, skin, dark)
            } else {
                self.accent.resolved_rgb(skin, dark)
            }
        } else {
            self.accent.resolved_rgb(skin, dark)
        };
        (dark, build_skin_palette(skin, dark, accent_rgb))
    }
}

const fn hex_color(hex: u32) -> Color {
    Color::rgba(
        ((hex >> 16) & 0xff) as u8,
        ((hex >> 8) & 0xff) as u8,
        (hex & 0xff) as u8,
        255,
    )
}

const fn unpack_rgb(hex: u32) -> (u8, u8, u8) {
    (
        ((hex >> 16) & 0xff) as u8,
        ((hex >> 8) & 0xff) as u8,
        (hex & 0xff) as u8,
    )
}

const fn pack_rgb(r: u8, g: u8, b: u8) -> u32 {
    ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}

const fn color_rgb24(c: Color) -> u32 {
    (c.0 >> 8) & 0x00ff_ffff
}

fn mix_rgb(base: u32, tint: u32, weight: f32) -> u32 {
    let w = weight.clamp(0.0, 1.0);
    let inv = 1.0 - w;
    let (br, bg, bb) = unpack_rgb(base);
    let (tr, tg, tb) = unpack_rgb(tint);
    let blend = |a: u8, b: u8| -> u8 {
        ((a as f32) * inv + (b as f32) * w)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    pack_rgb(blend(br, tr), blend(bg, tg), blend(bb, tb))
}

fn srgb_channel_linear(c: u8) -> f64 {
    let v = c as f64 / 255.0;
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG 2.1 relative luminance in `0.0..=1.0`.
#[allow(dead_code)]
pub fn relative_luminance(color: Color) -> f64 {
    let c = color.0;
    let r = ((c >> 24) & 0xff) as u8;
    let g = ((c >> 16) & 0xff) as u8;
    let b = ((c >> 8) & 0xff) as u8;
    0.2126 * srgb_channel_linear(r)
        + 0.7152 * srgb_channel_linear(g)
        + 0.0722 * srgb_channel_linear(b)
}

/// WCAG 2.1 contrast ratio in `1.0..=21.0`.
#[allow(dead_code)]
pub fn contrast_ratio(a: Color, b: Color) -> f64 {
    let l1 = relative_luminance(a);
    let l2 = relative_luminance(b);
    let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}

fn dark_on_accent_color(skin: PlatformSkin) -> Color {
    match skin {
        PlatformSkin::AppleDesktop => hex_color(0x1d1d1f),
        PlatformSkin::FluentWin11 | PlatformSkin::Material3Android => hex_color(0x0e141b),
    }
}

/// Picks `#FFFFFF` or a deep ink (`#0E141B` / `#1D1D1F`) for maximum WCAG AA legibility.
#[allow(dead_code)]
pub fn choose_on_accent(accent: Color, skin: PlatformSkin) -> Color {
    let white = hex_color(0xffffff);
    let dark_ink = dark_on_accent_color(skin);
    if contrast_ratio(accent, dark_ink) > contrast_ratio(accent, white) {
        dark_ink
    } else {
        white
    }
}

/// Picks dark `#111827` for light swatches or `#FFFFFF` for dark swatches using WCAG 2.1
/// relative luminance / contrast ratio so accent swatch checkmarks satisfy WCAG AA (>= 4.5:1)
/// in both Light and Dark mode.
#[allow(dead_code)]
pub fn swatch_check_color(rgb: u32) -> Color {
    let swatch = hex_color(rgb);
    let dark = hex_color(0x111827);
    let white = hex_color(0xffffff);
    if contrast_ratio(swatch, dark) >= contrast_ratio(swatch, white) {
        dark
    } else {
        white
    }
}

fn rgb_to_hsl(rgb: u32) -> (f32, f32, f32) {
    let (r8, g8, b8) = unpack_rgb(rgb);
    let r = r8 as f32 / 255.0;
    let g = g8 as f32 / 255.0;
    let b = b8 as f32 / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) * 0.5;
    let delta = max - min;
    if delta < 1e-6 {
        return (0.0, 0.0, l);
    }
    let s = if l > 0.5 {
        delta / (2.0 - max - min)
    } else {
        delta / (max + min)
    };
    let mut h = if (max - r).abs() < 1e-6 {
        ((g - b) / delta) + if g < b { 6.0 } else { 0.0 }
    } else if (max - g).abs() < 1e-6 {
        ((b - r) / delta) + 2.0
    } else {
        ((r - g) / delta) + 4.0
    };
    h /= 6.0;
    (h.rem_euclid(1.0), s.clamp(0.0, 1.0), l.clamp(0.0, 1.0))
}

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> u32 {
    let h = h.rem_euclid(1.0);
    let s = s.clamp(0.0, 1.0);
    let l = l.clamp(0.0, 1.0);
    if s < 1e-6 {
        let v = (l * 255.0).round().clamp(0.0, 255.0) as u8;
        return pack_rgb(v, v, v);
    }
    let q = if l < 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let p = 2.0 * l - q;
    let hue_to_rgb = |mut t: f32| -> f32 {
        if t < 0.0 {
            t += 1.0;
        }
        if t > 1.0 {
            t -= 1.0;
        }
        if t < 1.0 / 6.0 {
            p + (q - p) * 6.0 * t
        } else if t < 0.5 {
            q
        } else if t < 2.0 / 3.0 {
            p + (q - p) * (2.0 / 3.0 - t) * 6.0
        } else {
            p
        }
    };
    let r = (hue_to_rgb(h + 1.0 / 3.0) * 255.0).round().clamp(0.0, 255.0) as u8;
    let g = (hue_to_rgb(h) * 255.0).round().clamp(0.0, 255.0) as u8;
    let b = (hue_to_rgb(h - 1.0 / 3.0) * 255.0).round().clamp(0.0, 255.0) as u8;
    pack_rgb(r, g, b)
}

/// Normalizes an arbitrary OS accent color so that it renders vibrantly in the
/// active appearance and strictly satisfies WCAG AA (`>= 4.5:1`) against `on_accent`.
fn normalize_dynamic_accent(raw_rgb: u32, skin: PlatformSkin, dark: bool) -> u32 {
    let (h, s_raw, l_raw) = rgb_to_hsl(raw_rgb);
    let s = if s_raw < 0.08 {
        // Preserve grayscale system accents as clean neutral slate.
        s_raw.min(0.06)
    } else if dark {
        s_raw.clamp(0.42, 0.88)
    } else {
        s_raw.clamp(0.45, 0.88)
    };
    let mut l = if dark {
        l_raw.clamp(0.66, 0.78)
    } else {
        l_raw.clamp(0.28, 0.42)
    };

    let target_fg = if dark {
        dark_on_accent_color(skin)
    } else {
        hex_color(0xffffff)
    };
    let mut candidate = hsl_to_rgb(h, s, l);
    for _ in 0..24 {
        if contrast_ratio(hex_color(candidate), target_fg) >= 4.55 {
            break;
        }
        l = if dark {
            (l + 0.025).min(0.92)
        } else {
            (l - 0.025).max(0.14)
        };
        candidate = hsl_to_rgb(h, s, l);
    }
    candidate
}

fn ensure_ink_contrast(ink_rgb: u32, surface: Color, dark: bool) -> u32 {
    let (h, s, mut l) = rgb_to_hsl(ink_rgb);
    let mut candidate = ink_rgb;
    for _ in 0..24 {
        if contrast_ratio(hex_color(candidate), surface) >= 4.6 {
            break;
        }
        l = if dark {
            (l + 0.03).min(0.95)
        } else {
            (l - 0.03).max(0.12)
        };
        candidate = hsl_to_rgb(h, s, l);
    }
    candidate
}

fn derive_accent_tokens(
    accent_rgb: u32,
    bg_card: Color,
    skin: PlatformSkin,
    dark: bool,
) -> (Color, Color, Color, Color, Color, Color, Color) {
    let card_rgb = color_rgb24(bg_card);
    let accent = hex_color(accent_rgb);
    let on_accent = choose_on_accent(accent, skin);
    let accent_hover = if dark {
        hex_color(mix_rgb(accent_rgb, 0xffffff, 0.14))
    } else {
        hex_color(mix_rgb(accent_rgb, 0x000000, 0.14))
    };
    let accent_soft = if dark {
        hex_color(mix_rgb(card_rgb, accent_rgb, 0.18))
    } else {
        hex_color(mix_rgb(card_rgb, accent_rgb, 0.10))
    };
    let accent_border = if dark {
        hex_color(mix_rgb(card_rgb, accent_rgb, 0.36))
    } else {
        hex_color(mix_rgb(card_rgb, accent_rgb, 0.28))
    };
    let accent_border_strong = if dark {
        hex_color(mix_rgb(card_rgb, accent_rgb, 0.56))
    } else {
        hex_color(mix_rgb(card_rgb, accent_rgb, 0.48))
    };
    let raw_ink = if dark {
        mix_rgb(accent_rgb, 0xffffff, 0.20)
    } else {
        mix_rgb(accent_rgb, 0x000000, 0.16)
    };
    let accent_ink = hex_color(ensure_ink_contrast(raw_ink, accent_soft, dark));
    (
        accent,
        accent_hover,
        accent_soft,
        accent_border,
        accent_border_strong,
        accent_ink,
        on_accent,
    )
}

fn derive_primary_container(accent_rgb: u32, skin: PlatformSkin, dark: bool) -> (Color, Color) {
    let (h, s_raw, _) = rgb_to_hsl(accent_rgb);
    if dark {
        let s = if s_raw < 0.08 {
            s_raw.min(0.08)
        } else {
            s_raw.clamp(0.35, 0.68)
        };
        let container_rgb = hsl_to_rgb(h, s, 0.26);
        let container = hex_color(container_rgb);
        let raw_on = hsl_to_rgb(h, s_raw.clamp(0.0, 0.85), 0.90);
        let on_container = hex_color(ensure_ink_contrast(raw_on, container, true));
        (container, on_container)
    } else {
        let tint_weight = match skin {
            PlatformSkin::Material3Android => 0.18,
            PlatformSkin::FluentWin11 | PlatformSkin::AppleDesktop => 0.14,
        };
        let container_rgb = mix_rgb(0xffffff, accent_rgb, tint_weight);
        let container = hex_color(container_rgb);
        let raw_on = mix_rgb(accent_rgb, 0x000000, 0.48);
        let on_container = hex_color(ensure_ink_contrast(raw_on, container, false));
        (container, on_container)
    }
}

/// Deterministic 7-tone jewel palette lookup for a host/peer key (FNV-1a 64-bit hash).
pub fn host_tone_for_key(p: &UiPalette, key: &str) -> HostTonePalette {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    p.host_tones[(hash as usize) % p.host_tones.len()]
}

/// High-saturation 3-stop desktop screen thumbnail gradient tuned for light and dark themes.
#[allow(dead_code)]
pub(crate) fn screen_thumb_gradient(p: &UiPalette, index: usize) -> (Color, Color, Color) {
    const LIGHT_STOPS: [(u32, u32, u32); 6] = [
        (0x0052d4, 0x2b7fff, 0x38bdf8), // Bloom Sapphire
        (0x4338ca, 0x7c3aed, 0xc084fc), // Sequoia Aurora
        (0x047857, 0x0d9488, 0x22d3ee), // Oceanic Emerald
        (0xd97706, 0xf43f5e, 0xfb7185), // Sunset Coral
        (0x1d4ed8, 0x4f46e5, 0x60a5fa), // Cobalt Mist
        (0x9d174d, 0xdb2777, 0xa855f7), // Berry Prism
    ];
    const DARK_STOPS: [(u32, u32, u32); 6] = [
        (0x0b3a8f, 0x1d63dc, 0x29a3e6),
        (0x31259c, 0x5f2bc9, 0x9b5de5),
        (0x065f46, 0x0b7a75, 0x14b8d4),
        (0xb45309, 0xd6284c, 0xe85d75),
        (0x163aa3, 0x3b33b8, 0x4b89e6),
        (0x7c123c, 0xb51d60, 0x863dd1),
    ];
    let table = if p.is_dark() { &DARK_STOPS } else { &LIGHT_STOPS };
    let (c1, c2, c3) = table[index % table.len()];
    (hex_color(c1), hex_color(c2), hex_color(c3))
}

/// Applies `font-variant-numeric: tabular-nums` to any `Styled` NSH element so numeric
/// counters, latencies, ports, and telemetry columns stay aligned without jitter.
#[allow(dead_code)]
pub(crate) fn with_tabular_nums<S: nsh_core::prelude::Styled>(element: S) -> S {
    element.tabular_nums()
}

/// Builds a `Text` node pre-styled with `tabular-nums` (equal-width digits).
#[allow(dead_code)]
pub(crate) fn tabular_text(
    value: impl nsh_core::prelude::IntoReactive<nsh_core::prelude::SharedString>,
) -> nsh_core::prelude::Text {
    nsh_core::prelude::text(value).tabular_nums()
}

fn build_skin_palette(skin: PlatformSkin, dark: bool, accent_rgb: u32) -> UiPalette {
    let mut p = match (skin, dark) {
        (PlatformSkin::FluentWin11, false) => fluent_light_base(),
        (PlatformSkin::FluentWin11, true) => fluent_dark_base(),
        (PlatformSkin::Material3Android, false) => m3_light_base(accent_rgb),
        (PlatformSkin::Material3Android, true) => m3_dark_base(accent_rgb),
        (PlatformSkin::AppleDesktop, false) => apple_light_base(),
        (PlatformSkin::AppleDesktop, true) => apple_dark_base(),
    };

    let accent_ref_card = match (skin, dark) {
        (PlatformSkin::FluentWin11, false) => hex_color(0xffffff),
        (PlatformSkin::FluentWin11, true) => hex_color(0x2b2b2b),
        _ => p.bg_card,
    };

    let (
        accent,
        accent_hover,
        accent_soft,
        accent_border,
        accent_border_strong,
        accent_ink,
        on_accent,
    ) = derive_accent_tokens(accent_rgb, accent_ref_card, skin, dark);
    let (primary_container, on_primary_container) = derive_primary_container(accent_rgb, skin, dark);

    p.accent = accent;
    p.accent_hover = accent_hover;
    p.accent_soft = accent_soft;
    p.accent_border = accent_border;
    p.accent_border_strong = accent_border_strong;
    p.accent_ink = accent_ink;
    p.on_accent = on_accent;
    p.primary_container = primary_container;
    p.on_primary_container = on_primary_container;
    p.banner_blue_bg = accent_soft;
    p.note_blue_ink = accent_ink;
    p.terminal_prompt = if dark {
        accent
    } else {
        hex_color(mix_rgb(accent_rgb, 0xffffff, 0.38))
    };
    p
}

/// Translucent Win11 right-hand inspector pane background (Mica layer tint).
pub(crate) fn fluent_inspector_pane_bg(p: UiPalette) -> Color {
    if p.is_dark() {
        Color::rgba(44, 44, 44, 115)
    } else {
        Color::rgba(255, 255, 255, 112)
    }
}

/// Subtle translucent ambient Mica gradient painted over Windows DWM Mica so the chrome
/// shell retains cool accent-tinted depth even over dark/monochrome wallpapers or unfocused windows.
pub(crate) fn fluent_mica_ambient_stops(p: UiPalette) -> (Color, Color, Color) {
    let accent_rgb = color_rgb24(p.accent);
    if p.is_dark() {
        let top_left = mix_rgb(0x1b1d22, accent_rgb, 0.14);
        let (r, g, b) = unpack_rgb(top_left);
        (
            Color::rgba(r, g, b, 158),
            Color::rgba(27, 29, 34, 140),
            Color::rgba(31, 31, 31, 148),
        )
    } else {
        let top_left = mix_rgb(0xecf1f8, accent_rgb, 0.12);
        let (r, g, b) = unpack_rgb(top_left);
        (
            Color::rgba(r, g, b, 152),
            Color::rgba(236, 241, 248, 138),
            Color::rgba(242, 244, 248, 146),
        )
    }
}

/// WinUI 3 dark-mode 1px top specular inset sheen on translucent cards (`inset 0 1px 0 rgba(255,255,255,0.045)`).
pub(crate) fn fluent_card_inset_shadow(p: UiPalette) -> Option<nsh_core::prelude::BoxShadow> {
    if p.is_dark() {
        Some(nsh_core::prelude::BoxShadow {
            inset: true,
            offset_y: nsh_core::prelude::px(1.0),
            blur: nsh_core::prelude::px(0.0),
            color: Color::rgba(255, 255, 255, 12),
            ..nsh_core::prelude::BoxShadow::default()
        })
    } else {
        None
    }
}

/// Internal horizontal divider inside Win11 cards/expanders (subtle hairline distinct from outer card stroke).
pub(crate) fn fluent_divider_color(p: UiPalette) -> Color {
    if p.is_dark() {
        Color::rgba(255, 255, 255, 18)
    } else {
        Color::rgba(0, 0, 0, 15)
    }
}

/// Recessed monitor-stage border inside Win11 device cards.
pub(crate) fn fluent_stage_border(p: UiPalette) -> Color {
    if p.is_dark() {
        Color::rgba(255, 255, 255, 15)
    } else {
        Color::rgba(0, 0, 0, 13)
    }
}

/// Active pill fill inside a Win11 Fluent segmented control.
pub(crate) fn fluent_segmented_active_bg(p: UiPalette) -> Color {
    if p.is_dark() {
        Color::rgba(255, 255, 255, 24)
    } else {
        Color::rgba(255, 255, 255, 245)
    }
}

/// Win11 ContentDialog modal backdrop scrim.
pub(crate) fn fluent_dialog_scrim_bg(p: UiPalette) -> Color {
    if p.is_dark() {
        Color::rgba(0, 0, 0, 148)
    } else {
        Color::rgba(15, 23, 42, 92)
    }
}

/// Win11 ContentDialog elevation shadow color.
pub(crate) fn fluent_dialog_shadow(p: UiPalette) -> Color {
    if p.is_dark() {
        Color::rgba(0, 0, 0, 160)
    } else {
        Color::rgba(15, 23, 42, 64)
    }
}

/// Material 3 modal bottom-sheet backdrop scrim (`rgba(0,0,0,0.44)`).
pub(crate) fn m3_bottom_sheet_scrim_bg() -> Color {
    Color::rgba(0, 0, 0, 112)
}

fn fluent_light_base() -> UiPalette {
    UiPalette {
        bg_outer: hex_color(0xedf1f7),
        bg_rail: hex_color(0xedf1f7),
        bg_canvas: Color::rgba(255, 255, 255, 128),
        bg_card: Color::rgba(255, 255, 255, 179),
        bg_elevated: hex_color(0xfbfbfb),
        bg_dialog_footer: hex_color(0xf3f3f3),
        bg_well: hex_color(0xf2f2f2),
        bg_subtle: Color::rgba(235, 238, 244, 194),
        bg_hover: Color::rgba(255, 255, 255, 219),
        border: Color::rgba(0, 0, 0, 15),
        border_strong: Color::rgba(0, 0, 0, 17),
        switch_off_border: Color::rgba(0, 0, 0, 112),
        ctrl_border_bottom: Color::rgba(0, 0, 0, 41),
        card_hover_border: Color::rgba(0, 0, 0, 33),
        text_1: hex_color(0x1a1a1a),
        text_2: Color::rgba(0, 0, 0, 156),
        text_3: Color::rgba(0, 0, 0, 112),
        green: hex_color(0x0f7b0f),
        green_soft: hex_color(0xdff6dd),
        green_border: hex_color(0xb4e3b0),
        green_ink: hex_color(0x0b5e0b),
        amber: hex_color(0x9d5d00),
        amber_soft: hex_color(0xf7efe0),
        amber_border: hex_color(0xe2cca4),
        amber_ink: hex_color(0x8a5100),
        red: hex_color(0xc42b1c),
        red_soft: hex_color(0xfde7e9),
        red_border: hex_color(0xf3b7bd),
        red_hover: hex_color(0xf9d1d5),
        red_ink: hex_color(0x9a1d12),
        on_red: hex_color(0xffffff),
        dot_offline: Color::rgba(0, 0, 0, 107),
        progress_track: hex_color(0xdfdfdf),
        ..UiPalette::light()
    }
}

fn fluent_dark_base() -> UiPalette {
    UiPalette {
        bg_outer: hex_color(0x1b1d22),
        bg_rail: hex_color(0x1c1e23),
        bg_canvas: Color::rgba(58, 58, 58, 77),
        bg_card: Color::rgba(255, 255, 255, 13),
        bg_elevated: hex_color(0x2b2b2b),
        bg_dialog_footer: hex_color(0x202020),
        bg_well: hex_color(0x202020),
        bg_subtle: Color::rgba(0, 0, 0, 61),
        bg_hover: Color::rgba(255, 255, 255, 21),
        border: Color::rgba(0, 0, 0, 46),
        border_strong: Color::rgba(255, 255, 255, 19),
        switch_off_border: Color::rgba(255, 255, 255, 138),
        ctrl_border_bottom: Color::rgba(0, 0, 0, 38),
        card_hover_border: Color::rgba(255, 255, 255, 38),
        text_1: hex_color(0xffffff),
        text_2: Color::rgba(255, 255, 255, 189),
        text_3: Color::rgba(255, 255, 255, 128),
        green: hex_color(0x6ccb5f),
        green_soft: hex_color(0x1c3320),
        green_border: hex_color(0x2e5634),
        green_ink: hex_color(0xa5e39b),
        amber: hex_color(0xf2c94c),
        amber_soft: Color::rgba(67, 53, 25, 217),
        amber_border: Color::rgba(252, 225, 0, 51),
        amber_ink: hex_color(0xf2c94c),
        red: hex_color(0xff99a4),
        red_soft: hex_color(0x3e2226),
        red_border: hex_color(0x753941),
        red_hover: hex_color(0x522b31),
        red_ink: hex_color(0xffc7ce),
        on_red: hex_color(0x0e141b),
        dot_offline: Color::rgba(255, 255, 255, 107),
        progress_track: hex_color(0x454545),
        toast_bg: hex_color(0x343438),
        toast_text: hex_color(0xf8fafc),
        ..UiPalette::dark()
    }
}

fn m3_light_base(accent_rgb: u32) -> UiPalette {
    // M3 5-step surface ladder with subtle 4%~6% accent tonal tinting.
    UiPalette {
        bg_outer: hex_color(mix_rgb(0xedf0f6, accent_rgb, 0.04)),
        bg_rail: hex_color(mix_rgb(0xf0f3f8, accent_rgb, 0.05)),
        bg_canvas: hex_color(mix_rgb(0xfaf9fd, accent_rgb, 0.04)),
        bg_card: hex_color(0xffffff),
        bg_elevated: hex_color(0xeceef4),
        bg_dialog_footer: hex_color(mix_rgb(0xe3e7f0, accent_rgb, 0.05)),
        bg_well: hex_color(mix_rgb(0xe8ecf4, accent_rgb, 0.05)),
        bg_subtle: hex_color(mix_rgb(0xe9eef6, accent_rgb, 0.06)),
        bg_hover: hex_color(mix_rgb(0xe0e6f0, accent_rgb, 0.06)),
        border: hex_color(mix_rgb(0xdde2ea, accent_rgb, 0.05)),
        border_strong: hex_color(mix_rgb(0xc2c8d4, accent_rgb, 0.06)),
        switch_off_border: hex_color(0x74777f),
        ctrl_border_bottom: hex_color(mix_rgb(0xc2c8d4, accent_rgb, 0.06)),
        card_hover_border: hex_color(mix_rgb(0xb4bcc9, accent_rgb, 0.06)),
        text_1: hex_color(0x1a1c20),
        text_2: hex_color(0x44474f),
        text_3: hex_color(0x74777f),
        green: hex_color(0x146c2e),
        green_soft: hex_color(0xe6f4ea),
        green_border: hex_color(0xa8dab5),
        green_ink: hex_color(0x0d5322),
        amber: hex_color(0x9a5700),
        amber_soft: hex_color(0xfef3e0),
        amber_border: hex_color(0xf6ce8b),
        amber_ink: hex_color(0x7a4300),
        red: hex_color(0xb3261e),
        red_soft: hex_color(0xfceeee),
        red_border: hex_color(0xf2b8b5),
        red_hover: hex_color(0xf9dedc),
        red_ink: hex_color(0x8c1d18),
        on_red: hex_color(0xffffff),
        dot_offline: hex_color(0xa6aab4),
        progress_track: hex_color(mix_rgb(0xdde2ea, accent_rgb, 0.05)),
        ..UiPalette::light()
    }
}

fn m3_dark_base(accent_rgb: u32) -> UiPalette {
    // Strict M3 dark surface ladder (never pure #000000) with 4%~6% accent tonal blend.
    UiPalette {
        bg_outer: hex_color(mix_rgb(0x0e1015, accent_rgb, 0.04)),
        bg_canvas: hex_color(mix_rgb(0x111318, accent_rgb, 0.04)),
        bg_rail: hex_color(mix_rgb(0x1d2024, accent_rgb, 0.05)),
        bg_card: hex_color(mix_rgb(0x1e2025, accent_rgb, 0.05)),
        bg_elevated: hex_color(0x282a2f),
        bg_dialog_footer: hex_color(mix_rgb(0x212328, accent_rgb, 0.05)),
        bg_well: hex_color(mix_rgb(0x282a2f, accent_rgb, 0.05)),
        bg_subtle: hex_color(mix_rgb(0x282a2f, accent_rgb, 0.06)),
        bg_hover: hex_color(mix_rgb(0x32353c, accent_rgb, 0.06)),
        border: hex_color(mix_rgb(0x363940, accent_rgb, 0.05)),
        border_strong: hex_color(mix_rgb(0x4c5059, accent_rgb, 0.06)),
        switch_off_border: hex_color(0x8e9099),
        ctrl_border_bottom: hex_color(mix_rgb(0x4c5059, accent_rgb, 0.06)),
        card_hover_border: hex_color(mix_rgb(0x5e636e, accent_rgb, 0.06)),
        text_1: hex_color(0xe2e2e9),
        text_2: hex_color(0xc4c6d0),
        text_3: hex_color(0x8e9099),
        green: hex_color(0x7dd88a),
        green_soft: hex_color(0x17311e),
        green_border: hex_color(0x2d5d39),
        green_ink: hex_color(0xb7f0be),
        amber: hex_color(0xffb951),
        amber_soft: hex_color(0x382912),
        amber_border: hex_color(0x6e4e1f),
        amber_ink: hex_color(0xffdcaa),
        red: hex_color(0xf2b8b5),
        red_soft: hex_color(0x3f1f21),
        red_border: hex_color(0x7a393d),
        red_hover: hex_color(0x55292c),
        red_ink: hex_color(0xf9dedc),
        on_red: hex_color(0x0e141b),
        dot_offline: hex_color(0x6f727a),
        progress_track: hex_color(0x3a3d45),
        toast_bg: hex_color(0x2e3138),
        toast_text: hex_color(0xf1f3f8),
        ..UiPalette::dark()
    }
}

fn apple_light_base() -> UiPalette {
    UiPalette {
        bg_outer: hex_color(0xebedf0),
        bg_rail: hex_color(0xefeff4),
        bg_canvas: hex_color(0xf5f5f7),
        bg_card: hex_color(0xffffff),
        bg_elevated: hex_color(0xffffff),
        bg_dialog_footer: hex_color(0xf5f5f7),
        bg_well: hex_color(0xe8e8ed),
        bg_subtle: hex_color(0xebebf0),
        bg_hover: hex_color(0xe3e3e8),
        border: hex_color(0xe5e5ea),
        border_strong: hex_color(0xd1d1d6),
        switch_off_border: Color::rgba(0, 0, 0, 96),
        ctrl_border_bottom: Color::rgba(0, 0, 0, 36),
        card_hover_border: hex_color(0xc7c7cc),
        text_1: hex_color(0x1d1d1f),
        text_2: hex_color(0x6e6e73),
        text_3: hex_color(0x8e8e93),
        green: hex_color(0x1f8a36),
        green_soft: hex_color(0xebfaee),
        green_border: hex_color(0xb7efc2),
        green_ink: hex_color(0x157a28),
        amber: hex_color(0xb26300),
        amber_soft: hex_color(0xfff7e6),
        amber_border: hex_color(0xffe0a3),
        amber_ink: hex_color(0x8a4c00),
        red: hex_color(0xd72e24),
        red_soft: hex_color(0xfff0ef),
        red_border: hex_color(0xffcac7),
        red_hover: hex_color(0xffe2e0),
        red_ink: hex_color(0xa61c14),
        on_red: hex_color(0xffffff),
        dot_offline: hex_color(0xc7c7cc),
        progress_track: hex_color(0xe5e5ea),
        ..UiPalette::light()
    }
}

fn apple_dark_base() -> UiPalette {
    UiPalette {
        bg_outer: hex_color(0x141416),
        bg_rail: hex_color(0x18181a),
        bg_canvas: hex_color(0x1e1e1e),
        bg_card: hex_color(0x2c2c2e),
        bg_elevated: hex_color(0x242426),
        bg_dialog_footer: hex_color(0x1c1c1e),
        bg_well: hex_color(0x262628),
        bg_subtle: hex_color(0x3a3a3c),
        bg_hover: hex_color(0x444446),
        border: Color::rgba(255, 255, 255, 26),
        border_strong: Color::rgba(255, 255, 255, 44),
        switch_off_border: Color::rgba(255, 255, 255, 120),
        ctrl_border_bottom: Color::rgba(255, 255, 255, 44),
        card_hover_border: Color::rgba(255, 255, 255, 64),
        text_1: hex_color(0xf5f5f7),
        text_2: hex_color(0xaeaeb2),
        text_3: hex_color(0x8e8e93),
        green: hex_color(0x30d158),
        green_soft: hex_color(0x132e1c),
        green_border: hex_color(0x245936),
        green_ink: hex_color(0x86efac),
        amber: hex_color(0xffb340),
        amber_soft: hex_color(0x382a14),
        amber_border: hex_color(0x6b4d1e),
        amber_ink: hex_color(0xffd699),
        red: hex_color(0xff6961),
        red_soft: hex_color(0x3b1e20),
        red_border: hex_color(0x73353a),
        red_hover: hex_color(0x52272b),
        red_ink: hex_color(0xffb3ae),
        on_red: hex_color(0x1d1d1f),
        dot_offline: hex_color(0x636366),
        progress_track: hex_color(0x48484a),
        toast_bg: hex_color(0x323236),
        toast_text: hex_color(0xf5f5f7),
        ..UiPalette::dark()
    }
}

/// Extracts the base accent (`0xRRGGBB`) from Windows `Explorer\Accent\AccentPalette`
/// (8 consecutive `RGBX` swatches; index 3 is the primary accent color).
#[allow(dead_code)]
fn parse_windows_accent_palette(bytes: &[u8]) -> Option<u32> {
    if bytes.len() < 16 {
        return None;
    }
    Some(pack_rgb(bytes[12], bytes[13], bytes[14]))
}

/// Converts Windows `DWM\AccentColor` (`0xAABBGGRR`) into `0xRRGGBB`.
#[allow(dead_code)]
const fn parse_windows_dwm_accent_dword(raw: u32) -> u32 {
    let r = (raw & 0xff) as u8;
    let g = ((raw >> 8) & 0xff) as u8;
    let b = ((raw >> 16) & 0xff) as u8;
    pack_rgb(r, g, b)
}

#[cfg(all(windows, feature = "host-runtime"))]
mod win_native {
    use nsh_platform_windows::windows::{
        Win32::{
            Foundation::{HWND, LPARAM},
            Graphics::Dwm::{
                DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWINDOWATTRIBUTE, DwmSetWindowAttribute,
            },
            System::{
                Registry::{
                    HKEY, HKEY_CURRENT_USER, RRF_RT_REG_BINARY, RRF_RT_REG_DWORD, RegGetValueW,
                },
                Threading::GetCurrentProcessId,
            },
            UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId},
        },
        core::{BOOL, HSTRING, PCWSTR},
    };

    fn reg_dword(root: HKEY, subkey: &str, value: &str) -> Option<u32> {
        let subkey_w = HSTRING::from(subkey);
        let value_w = HSTRING::from(value);
        let mut data: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        // SAFETY: `subkey_w` and `value_w` are valid NUL-terminated UTF-16 strings and
        // `data` has exact size `size`.
        let status = unsafe {
            RegGetValueW(
                root,
                PCWSTR(subkey_w.as_ptr()),
                PCWSTR(value_w.as_ptr()),
                RRF_RT_REG_DWORD,
                None,
                Some(&mut data as *mut u32 as *mut _),
                Some(&mut size),
            )
        };
        status.is_ok().then_some(data)
    }

    fn reg_binary(root: HKEY, subkey: &str, value: &str, buf: &mut [u8]) -> Option<usize> {
        let subkey_w = HSTRING::from(subkey);
        let value_w = HSTRING::from(value);
        let mut size = buf.len() as u32;
        // SAFETY: `subkey_w` and `value_w` are valid NUL-terminated UTF-16 strings and
        // `buf` holds at least `size` writable bytes.
        let status = unsafe {
            RegGetValueW(
                root,
                PCWSTR(subkey_w.as_ptr()),
                PCWSTR(value_w.as_ptr()),
                RRF_RT_REG_BINARY,
                None,
                Some(buf.as_mut_ptr() as *mut _),
                Some(&mut size),
            )
        };
        status.is_ok().then_some(size as usize)
    }

    pub(super) fn detect_dark() -> bool {
        reg_dword(
            HKEY_CURRENT_USER,
            r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
            "AppsUseLightTheme",
        ) == Some(0)
    }

    pub(super) fn detect_accent_rgb() -> Option<u32> {
        let mut palette = [0u8; 32];
        if let Some(len) = reg_binary(
            HKEY_CURRENT_USER,
            r"Software\Microsoft\Windows\CurrentVersion\Explorer\Accent",
            "AccentPalette",
            &mut palette,
        ) && let Some(rgb) =
            super::parse_windows_accent_palette(&palette[..len.min(palette.len())])
        {
            return Some(rgb);
        }
        if let Some(raw) = reg_dword(
            HKEY_CURRENT_USER,
            r"Software\Microsoft\Windows\DWM",
            "AccentColor",
        ) {
            return Some(super::parse_windows_dwm_accent_dword(raw));
        }
        reg_dword(
            HKEY_CURRENT_USER,
            r"Software\Microsoft\Windows\DWM",
            "ColorizationColor",
        )
        .map(|raw| raw & 0x00ff_ffff)
    }

    pub(super) fn sync_window_theme(dark: bool) {
        struct Context {
            pid: u32,
            dark_val: i32,
        }

        unsafe extern "system" fn apply_to_own_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
            // SAFETY: `lparam` points to `Context` on the stack for the duration of `EnumWindows`.
            let ctx = unsafe { &*(lparam.0 as *const Context) };
            let mut window_pid: u32 = 0;
            // SAFETY: plain Win32 query on an enumerated window handle.
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut window_pid as *mut u32));
            }
            if window_pid == ctx.pid {
                let size = std::mem::size_of::<i32>() as u32;
                // SAFETY: `ctx.dark_val` is a valid BOOL-sized `i32` attribute value.
                let primary = unsafe {
                    DwmSetWindowAttribute(
                        hwnd,
                        DWMWA_USE_IMMERSIVE_DARK_MODE,
                        &ctx.dark_val as *const i32 as *const _,
                        size,
                    )
                };
                if primary.is_err() {
                    // Fallback for Windows 10 1903–2004 (pre-20H1 attribute ID 19).
                    // SAFETY: same BOOL-sized attribute value.
                    let _ = unsafe {
                        DwmSetWindowAttribute(
                            hwnd,
                            DWMWINDOWATTRIBUTE(19),
                            &ctx.dark_val as *const i32 as *const _,
                            size,
                        )
                    };
                }
            }
            BOOL(1)
        }

        // SAFETY: `GetCurrentProcessId` is always safe; `ctx` outlives `EnumWindows`.
        let ctx = Context {
            pid: unsafe { GetCurrentProcessId() },
            dark_val: i32::from(dark),
        };
        let _ = unsafe {
            EnumWindows(
                Some(apply_to_own_window),
                LPARAM(&ctx as *const Context as isize),
            )
        };
    }
}

pub fn detect_system_dark() -> bool {
    #[cfg(all(windows, feature = "host-runtime"))]
    {
        return win_native::detect_dark();
    }
    #[cfg(all(target_os = "android", not(test)))]
    {
        return std::panic::catch_unwind(nsh_core::element::dark).unwrap_or(false);
    }
    #[cfg(not(any(
        all(windows, feature = "host-runtime"),
        all(target_os = "android", not(test))
    )))]
    {
        false
    }
}

pub fn detect_system_accent_rgb() -> Option<u32> {
    #[cfg(all(windows, feature = "host-runtime"))]
    {
        return win_native::detect_accent_rgb();
    }
    #[cfg(target_os = "android")]
    {
        return crate::android_bridge::system_accent_rgb().map(|(r, g, b)| pack_rgb(r, g, b));
    }
    #[cfg(not(any(all(windows, feature = "host-runtime"), target_os = "android")))]
    {
        None
    }
}

pub fn sync_native_window_theme(dark: bool) {
    #[cfg(all(windows, feature = "host-runtime"))]
    {
        win_native::sync_window_theme(dark);
    }
    #[cfg(not(all(windows, feature = "host-runtime")))]
    {
        let _ = dark;
    }
}

/// Semantic shadow and thumbnail-chrome tokens kept centralized in `theme_v4`.
pub fn card_shadow_color(dark: bool) -> Color {
    if dark {
        Color::rgba(0, 0, 0, 72)
    } else {
        Color::rgba(15, 23, 42, 14)
    }
}

pub fn thumb_shadow_color(dark: bool) -> Color {
    if dark {
        Color::rgba(0, 0, 0, 96)
    } else {
        Color::rgba(15, 23, 42, 38)
    }
}

pub fn elevated_pill_shadow_color() -> Color {
    Color::rgba(0, 0, 0, 56)
}

pub fn fab_shadow_color() -> Color {
    Color::rgba(0, 0, 0, 48)
}

pub fn onboarding_card_shadow_color() -> Color {
    Color::rgba(15, 23, 42, 20)
}

pub fn thumb_chrome_bg() -> Color {
    Color::rgba(255, 255, 255, 42)
}

pub fn thumb_chrome_border() -> Color {
    Color::rgba(255, 255, 255, 48)
}

pub fn thumb_chrome_bar_strong() -> Color {
    Color::rgba(255, 255, 255, 130)
}

pub fn thumb_chrome_bar_soft() -> Color {
    Color::rgba(255, 255, 255, 72)
}

pub fn thumb_label_scrim() -> Color {
    Color::rgba(15, 23, 42, 180)
}

/// Pure white quiet-zone required for reliable QR scanning in both light and dark modes.
pub fn qr_quiet_zone_bg() -> Color {
    Color::rgba(255, 255, 255, 255)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fluent_win11_surfaces_and_default_blue_match_spec() {
        let cfg = ThemeConfig {
            appearance: AppearanceMode::Light,
            accent: AccentPreset::Blue,
            use_dynamic_system_accent: false,
        };
        let (dark, light_p) = cfg.resolve_palette(PlatformSkin::FluentWin11, true, None);
        assert!(!dark);
        assert!(!light_p.is_dark());
        assert_eq!(light_p.bg_canvas, Color::rgba(255, 255, 255, 128));
        assert_eq!(light_p.bg_rail, hex_color(0xedf1f7));
        assert_eq!(light_p.bg_card, Color::rgba(255, 255, 255, 179));
        assert_eq!(light_p.bg_elevated, hex_color(0xfbfbfb));
        assert_eq!(light_p.bg_dialog_footer, hex_color(0xf3f3f3));
        assert_eq!(light_p.bg_subtle, Color::rgba(235, 238, 244, 194));
        assert_eq!(light_p.bg_hover, Color::rgba(255, 255, 255, 219));
        assert_eq!(light_p.border, Color::rgba(0, 0, 0, 15));
        assert_eq!(light_p.border_strong, Color::rgba(0, 0, 0, 17));
        assert_eq!(light_p.switch_off_border, Color::rgba(0, 0, 0, 112));
        assert_eq!(light_p.ctrl_border_bottom, Color::rgba(0, 0, 0, 41));
        assert_eq!(light_p.accent, hex_color(0x0067c0));
        assert_eq!(light_p.on_accent, hex_color(0xffffff));

        let dark_cfg = ThemeConfig {
            appearance: AppearanceMode::Dark,
            ..cfg
        };
        let (dark, dark_p) = dark_cfg.resolve_palette(PlatformSkin::FluentWin11, false, None);
        assert!(dark);
        assert!(dark_p.is_dark());
        assert_eq!(dark_p.bg_canvas, Color::rgba(58, 58, 58, 77));
        assert_eq!(dark_p.bg_rail, hex_color(0x1c1e23));
        assert_eq!(dark_p.bg_card, Color::rgba(255, 255, 255, 13));
        assert_eq!(dark_p.bg_elevated, hex_color(0x2b2b2b));
        assert_eq!(dark_p.bg_dialog_footer, hex_color(0x202020));
        assert_eq!(dark_p.bg_subtle, Color::rgba(0, 0, 0, 61));
        assert_eq!(dark_p.bg_hover, Color::rgba(255, 255, 255, 21));
        assert_eq!(dark_p.border, Color::rgba(0, 0, 0, 46));
        assert_eq!(dark_p.border_strong, Color::rgba(255, 255, 255, 19));
        assert_eq!(dark_p.switch_off_border, Color::rgba(255, 255, 255, 138));
        assert_eq!(dark_p.ctrl_border_bottom, Color::rgba(0, 0, 0, 38));
        assert_eq!(dark_p.accent, hex_color(0x60cdff));
        assert_eq!(dark_p.on_accent, hex_color(0x0e141b));
        assert!(
            relative_luminance(dark_p.accent_soft) < 0.2,
            "Fluent dark accent_soft must derive from opaque #2B2B2B reference, not translucent white"
        );
    }

    #[test]
    fn material3_android_rejects_pure_black_and_tints_surfaces_by_accent() {
        let blue_dark = ThemeConfig {
            appearance: AppearanceMode::Dark,
            accent: AccentPreset::Blue,
            use_dynamic_system_accent: false,
        }
        .resolve_palette(PlatformSkin::Material3Android, false, None)
        .1;
        assert!(blue_dark.is_dark());
        assert_eq!(blue_dark.accent, hex_color(0xa8c7fa));
        assert_eq!(blue_dark.on_accent, hex_color(0x0e141b));
        for surface in [
            blue_dark.bg_outer,
            blue_dark.bg_canvas,
            blue_dark.bg_rail,
            blue_dark.bg_card,
            blue_dark.bg_elevated,
            blue_dark.bg_dialog_footer,
            blue_dark.bg_well,
            blue_dark.bg_subtle,
        ] {
            assert_ne!(
                surface,
                Color::BLACK,
                "Material 3 dark surfaces must never be pure #000000"
            );
        }
        assert_eq!(blue_dark.bg_elevated, hex_color(0x282a2f));

        let amber_light = ThemeConfig {
            appearance: AppearanceMode::Light,
            accent: AccentPreset::Amber,
            use_dynamic_system_accent: false,
        }
        .resolve_palette(PlatformSkin::Material3Android, false, None)
        .1;
        let blue_light = ThemeConfig {
            appearance: AppearanceMode::Light,
            accent: AccentPreset::Blue,
            use_dynamic_system_accent: false,
        }
        .resolve_palette(PlatformSkin::Material3Android, false, None)
        .1;
        assert_eq!(blue_light.accent, hex_color(0x0b57d0));
        assert_eq!(blue_light.on_accent, hex_color(0xffffff));
        assert_eq!(blue_light.bg_card, hex_color(0xffffff));
        assert_ne!(
            amber_light.bg_canvas, blue_light.bg_canvas,
            "M3 surface tone should subtly shift with accent color"
        );
        assert_ne!(amber_light.bg_subtle, blue_light.bg_subtle);
        assert_ne!(blue_dark.bg_card, blue_dark.bg_subtle);
        assert_ne!(blue_dark.bg_subtle, blue_dark.bg_hover);
        assert_ne!(blue_light.bg_card, blue_light.bg_subtle);
        assert_ne!(blue_light.bg_subtle, blue_light.bg_hover);
    }

    #[test]
    fn apple_desktop_surfaces_match_sequoia_light_and_dark() {
        let light = ThemeConfig {
            appearance: AppearanceMode::Light,
            accent: AccentPreset::Blue,
            use_dynamic_system_accent: false,
        }
        .resolve_palette(PlatformSkin::AppleDesktop, false, None)
        .1;
        assert!(!light.is_dark());
        assert_eq!(light.bg_canvas, hex_color(0xf5f5f7));
        assert_eq!(light.bg_rail, hex_color(0xefeff4));
        assert_eq!(light.bg_card, hex_color(0xffffff));
        assert_eq!(light.bg_subtle, hex_color(0xebebf0));
        assert_eq!(light.border, hex_color(0xe5e5ea));

        let dark = ThemeConfig {
            appearance: AppearanceMode::Dark,
            accent: AccentPreset::Blue,
            use_dynamic_system_accent: false,
        }
        .resolve_palette(PlatformSkin::AppleDesktop, false, None)
        .1;
        assert!(dark.is_dark());
        assert_eq!(dark.bg_canvas, hex_color(0x1e1e1e));
        assert_eq!(dark.bg_rail, hex_color(0x18181a));
        assert_eq!(dark.bg_card, hex_color(0x2c2c2e));
        assert_eq!(dark.bg_subtle, hex_color(0x3a3a3c));
        assert_eq!(dark.border, Color::rgba(255, 255, 255, 26));
    }

    #[test]
    fn all_presets_and_dynamic_accents_meet_wcag_aa_contrast() {
        let skins = [
            PlatformSkin::FluentWin11,
            PlatformSkin::Material3Android,
            PlatformSkin::AppleDesktop,
        ];
        for skin in skins {
            for mode in [AppearanceMode::Light, AppearanceMode::Dark] {
                for accent in AccentPreset::ALL {
                    let cfg = ThemeConfig {
                        appearance: mode,
                        accent,
                        use_dynamic_system_accent: false,
                    };
                    let (dark, p) = cfg.resolve_palette(skin, false, None);
                    assert_eq!(p.is_dark(), dark);
                    let on_accent_ratio = contrast_ratio(p.accent, p.on_accent);
                    assert!(
                        on_accent_ratio >= 4.5,
                        "preset {accent:?} on {skin:?} dark={dark}: contrast {on_accent_ratio:.2} < 4.5"
                    );
                    let ink_ratio = contrast_ratio(p.accent_ink, p.accent_soft);
                    assert!(
                        ink_ratio >= 4.5,
                        "accent_ink on accent_soft for {accent:?} on {skin:?} dark={dark}: {ink_ratio:.2} < 4.5"
                    );
                }

                for dynamic_rgb in [
                    0xffffff, 0x000000, 0xffff00, 0x00ff66, 0x001144, 0xff2d55, 0x7c3aed, 0x808080,
                ] {
                    let cfg = ThemeConfig {
                        appearance: mode,
                        accent: AccentPreset::Blue,
                        use_dynamic_system_accent: true,
                    };
                    let (dark, p) = cfg.resolve_palette(skin, false, Some(dynamic_rgb));
                    let on_accent_ratio = contrast_ratio(p.accent, p.on_accent);
                    assert!(
                        on_accent_ratio >= 4.5,
                        "dynamic #{dynamic_rgb:06x} on {skin:?} dark={dark}: contrast {on_accent_ratio:.2} < 4.5"
                    );
                    let ink_ratio = contrast_ratio(p.accent_ink, p.accent_soft);
                    assert!(
                        ink_ratio >= 4.5,
                        "dynamic ink #{dynamic_rgb:06x} on {skin:?} dark={dark}: {ink_ratio:.2} < 4.5"
                    );
                }
            }
        }
    }

    #[test]
    fn system_mode_tracks_system_dark_and_dynamic_toggle() {
        let cfg = ThemeConfig {
            appearance: AppearanceMode::System,
            accent: AccentPreset::Teal,
            use_dynamic_system_accent: false,
        };
        let (dark_false, p_light) =
            cfg.resolve_palette(PlatformSkin::FluentWin11, false, Some(0xff00aa));
        assert!(!dark_false);
        assert_eq!(p_light.accent, hex_color(0x007982));

        let (dark_true, p_dark) =
            cfg.resolve_palette(PlatformSkin::FluentWin11, true, Some(0xff00aa));
        assert!(dark_true);
        assert_eq!(p_dark.accent, hex_color(0x5de6f4));
        assert_eq!(p_dark.on_accent, hex_color(0x0e141b));

        let dynamic_cfg = ThemeConfig {
            use_dynamic_system_accent: true,
            ..cfg
        };
        let (_, p_dynamic) =
            dynamic_cfg.resolve_palette(PlatformSkin::FluentWin11, true, Some(0xff00aa));
        assert_ne!(p_dynamic.accent, p_dark.accent);

        let (_, p_fallback) = dynamic_cfg.resolve_palette(PlatformSkin::FluentWin11, true, None);
        assert_eq!(p_fallback.accent, p_dark.accent);
    }

    #[test]
    fn windows_registry_accent_parsers_decode_expected_channels() {
        let mut palette = [0u8; 32];
        // Index 3 (offset 12..15) is the primary RGBX accent swatch.
        palette[12] = 0x12;
        palette[13] = 0xab;
        palette[14] = 0xef;
        palette[15] = 0x00;
        assert_eq!(parse_windows_accent_palette(&palette), Some(0x12abef));
        assert_eq!(parse_windows_accent_palette(&palette[..8]), None);

        // Windows DWM AccentColor is stored as 0xAABBGGRR.
        assert_eq!(parse_windows_dwm_accent_dword(0xffef_ab12), 0x12abef);
    }

    #[test]
    fn elevated_surfaces_primary_containers_host_tones_and_thumbs_are_consistent() {
        let skins = [
            PlatformSkin::FluentWin11,
            PlatformSkin::Material3Android,
            PlatformSkin::AppleDesktop,
        ];
        for skin in skins {
            for mode in [AppearanceMode::Light, AppearanceMode::Dark] {
                let (_, p) = ThemeConfig {
                    appearance: mode,
                    accent: AccentPreset::Blue,
                    use_dynamic_system_accent: false,
                }
                .resolve_palette(skin, false, None);

                // Elevated surfaces & dialog footer must be 100% opaque across every skin.
                assert_eq!(
                    p.bg_elevated.0 & 0xff,
                    0xff,
                    "{skin:?} {mode:?}: bg_elevated must be 100% opaque"
                );
                assert_eq!(
                    p.bg_dialog_footer.0 & 0xff,
                    0xff,
                    "{skin:?} {mode:?}: bg_dialog_footer must be 100% opaque"
                );

                // M3 Expressive primary container & ink must satisfy WCAG AA >= 4.5:1.
                let pc_ratio = contrast_ratio(p.primary_container, p.on_primary_container);
                assert!(
                    pc_ratio >= 4.5,
                    "{skin:?} {mode:?}: primary_container contrast {pc_ratio:.2} < 4.5"
                );

                // Deterministic host tone mapping & distinct 7-tone jewel array.
                assert_eq!(host_tone_for_key(&p, "peer-alpha"), host_tone_for_key(&p, "peer-alpha"));
                for i in 0..p.host_tones.len() {
                    for j in (i + 1)..p.host_tones.len() {
                        assert_ne!(p.host_tones[i].fg, p.host_tones[j].fg);
                    }
                }

                // High-saturation screen thumbnail gradients cycle cleanly across indices.
                let g0 = screen_thumb_gradient(&p, 0);
                let g1 = screen_thumb_gradient(&p, 1);
                let g6 = screen_thumb_gradient(&p, 6);
                assert_ne!(g0, g1);
                assert_eq!(g0, g6);
            }
        }
    }

    #[test]
    fn swatch_check_color_meets_wcag_aa_across_all_accent_presets_and_modes() {
        assert_eq!(swatch_check_color(0xffffff), hex_color(0x111827));
        assert_eq!(swatch_check_color(0x000000), hex_color(0xffffff));

        let skins = [
            PlatformSkin::FluentWin11,
            PlatformSkin::Material3Android,
            PlatformSkin::AppleDesktop,
        ];
        for skin in skins {
            for dark in [false, true] {
                for preset in AccentPreset::ALL {
                    let rgb = preset.resolved_rgb(skin, dark);
                    let fg = swatch_check_color(rgb);
                    let ratio = contrast_ratio(hex_color(rgb), fg);
                    assert!(
                        ratio >= 4.5,
                        "{skin:?} dark={dark} {preset:?} (#{rgb:06x}): swatch check contrast {ratio:.2} < 4.5"
                    );
                }
            }
        }
    }
}

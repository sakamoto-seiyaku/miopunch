//! Stream labels for the NSH UI, independent of the host runtime.

use miocube_types::desktop_stream::{
    AudioHostState, DisplayDescriptor, clamp_audio_volume_percent,
};

/// Full label for lists: `显示器 2 · 2560×1440 @144Hz · 主屏`.
pub fn display_label(display: &DisplayDescriptor) -> String {
    let mut label = format!("{} · {}×{}", display.name, display.width, display.height);
    if display.refresh_hz > 0 {
        label.push_str(&format!(" @{}Hz", display.refresh_hz));
    }
    if display.primary {
        label.push_str(" · 主屏");
    }
    label
}

/// Label of the immersive system-key toggle.
pub fn immersive_keys_label(enabled: bool) -> &'static str {
    if enabled {
        "沉浸热键 · 已开启"
    } else {
        "沉浸热键 · 已关闭"
    }
}

/// Label of the constant-FPS toggle.
pub fn constant_fps_label(enabled: bool) -> &'static str {
    if enabled {
        "恒定帧率 · 已开启"
    } else {
        "恒定帧率 · 已关闭"
    }
}

/// Label of the host auto-mute toggle.
pub fn host_mute_label(enabled: bool) -> &'static str {
    if enabled {
        "被观看时自动静音本机扬声器 · 已开启"
    } else {
        "被观看时自动静音本机扬声器 · 已关闭"
    }
}

/// Label of the viewer sound toggle.
pub fn viewer_sound_label(enabled: bool) -> &'static str {
    if enabled {
        "声音：开"
    } else {
        "声音：关"
    }
}

/// Label of a viewer playback volume step.
pub fn audio_volume_label(percent: u8) -> &'static str {
    match clamp_audio_volume_percent(percent) {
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

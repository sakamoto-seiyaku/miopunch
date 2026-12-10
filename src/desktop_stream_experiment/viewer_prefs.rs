//! Persisted desktop-stream viewer preferences and bidirectional sync store.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use super::{Codec, EncodeResolutionCap, HostDisplayMode, MaxBitrate, StreamSettings, TargetFps};

pub const VIEWER_PREFS_FILE_NAME: &str = "desktop-stream-viewer-prefs.json";
pub const AUDIO_VOLUME_STEPS: [u8; 4] = [25, 50, 75, 100];

fn default_audio_enabled() -> bool {
    true
}

fn default_audio_volume_percent() -> u8 {
    100
}

fn default_host_mute_enabled() -> bool {
    true
}

/// Clamps any volume percentage to the discrete UI steps `{25, 50, 75, 100}`.
pub fn clamp_audio_volume_percent(percent: u8) -> u8 {
    match percent {
        0..=37 => 25,
        38..=62 => 50,
        63..=87 => 75,
        _ => 100,
    }
}

/// Persisted viewer-side desktop stream preferences stored atomically in
/// `<data_dir>/desktop-stream-viewer-prefs.json`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewerPrefs {
    pub codec: Codec,
    pub resolution_cap: EncodeResolutionCap,
    pub target_fps: TargetFps,
    pub max_bitrate: MaxBitrate,
    pub vsync: bool,
    pub hide_floating_button: bool,
    /// Host display resolution policy (`保持主机` / `跟随观看端`), independent
    /// of the encode-resolution cap.
    #[serde(default)]
    pub host_display_mode: HostDisplayMode,
    /// Last viewer-picked host display (`None` = host primary). The host
    /// falls back to its primary display when this one is gone.
    #[serde(default)]
    pub display_id: Option<u32>,
    /// Optional immersive system-key passthrough: while the viewer window is
    /// focused, `Win`, `Alt+Tab` and `Alt+Esc` go to the remote host.
    #[serde(default)]
    pub immersive_keys: bool,
    /// Parsec-style constant FPS (`恒定帧率`): the host repeats the last
    /// desktop frame (GPU-only) so the encoder keeps the target cadence on a
    /// static desktop. Off by default.
    #[serde(default)]
    pub constant_fps: bool,
    /// Whether viewer requests desktop audio from the host (`true` by default).
    #[serde(default = "default_audio_enabled")]
    pub audio_enabled: bool,
    /// Viewer local playback volume clamped to `{25, 50, 75, 100}` (`100` by default).
    #[serde(default = "default_audio_volume_percent")]
    pub audio_volume_percent: u8,
    /// Host-side preference: mute host local playback while a viewer is connected (`true` by default).
    #[serde(default = "default_host_mute_enabled")]
    pub host_mute_enabled: bool,
}

impl Default for ViewerPrefs {
    fn default() -> Self {
        Self {
            codec: Codec::Av1,
            resolution_cap: EncodeResolutionCap::Original,
            target_fps: TargetFps::Fps60,
            max_bitrate: MaxBitrate::Mbps10,
            vsync: true,
            hide_floating_button: false,
            host_display_mode: HostDisplayMode::KeepHost,
            display_id: None,
            immersive_keys: false,
            constant_fps: false,
            audio_enabled: true,
            audio_volume_percent: 100,
            host_mute_enabled: true,
        }
    }
}

impl ViewerPrefs {
    pub fn normalized(mut self) -> Self {
        self.audio_volume_percent = clamp_audio_volume_percent(self.audio_volume_percent);
        self
    }

    pub fn stream_settings(self) -> StreamSettings {
        StreamSettings {
            codec: self.codec,
            resolution_cap: self.resolution_cap,
            target_fps: self.target_fps,
            max_bitrate: self.max_bitrate,
            host_display_mode: self.host_display_mode,
            display_id: self.display_id,
            client_monitor_size: None,
            constant_fps: self.constant_fps,
            audio_enabled: self.audio_enabled,
        }
    }

    pub fn with_stream_settings(mut self, settings: StreamSettings) -> Self {
        self.codec = settings.codec;
        self.resolution_cap = settings.resolution_cap;
        self.target_fps = settings.target_fps;
        self.max_bitrate = settings.max_bitrate;
        self.host_display_mode = settings.host_display_mode;
        self.display_id = settings.display_id;
        self.constant_fps = settings.constant_fps;
        self.audio_enabled = settings.audio_enabled;
        self
    }

    pub fn path_in(data_dir: &Path) -> PathBuf {
        data_dir.join(VIEWER_PREFS_FILE_NAME)
    }

    /// Loads preferences from `<data_dir>/desktop-stream-viewer-prefs.json`.
    /// Missing, unreadable, or corrupt files safely fall back to defaults.
    pub fn load(data_dir: &Path) -> Self {
        let path = Self::path_in(data_dir);
        let Ok(bytes) = fs::read(&path) else {
            return Self::default();
        };
        serde_json::from_slice::<Self>(&bytes)
            .unwrap_or_default()
            .normalized()
    }

    /// Persists preferences atomically to `<data_dir>/desktop-stream-viewer-prefs.json`.
    pub fn save(&self, data_dir: &Path) -> io::Result<()> {
        fs::create_dir_all(data_dir)?;
        let normalized = self.normalized();
        let mut bytes = serde_json::to_vec_pretty(&normalized).map_err(io::Error::other)?;
        bytes.push(b'\n');
        crate::native_files::write_private_atomic(&Self::path_in(data_dir), &bytes)
    }
}

/// Field-level preference patch so concurrent edits from the NSH panel and
/// the viewer overlay merge cleanly without overwriting unrelated fields.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ViewerPrefsPatch {
    Codec(Codec),
    ResolutionCap(EncodeResolutionCap),
    TargetFps(TargetFps),
    MaxBitrate(MaxBitrate),
    HostDisplayMode(HostDisplayMode),
    DisplayId(Option<u32>),
    Vsync(bool),
    HideFloatingButton(bool),
    ImmersiveKeys(bool),
    ConstantFps(bool),
    AudioEnabled(bool),
    AudioVolumePercent(u8),
    HostMuteEnabled(bool),
}

impl ViewerPrefsPatch {
    pub fn apply(self, prefs: &mut ViewerPrefs) {
        match self {
            Self::Codec(codec) => prefs.codec = codec,
            Self::ResolutionCap(cap) => prefs.resolution_cap = cap,
            Self::TargetFps(fps) => prefs.target_fps = fps,
            Self::MaxBitrate(bitrate) => prefs.max_bitrate = bitrate,
            Self::HostDisplayMode(mode) => prefs.host_display_mode = mode,
            Self::DisplayId(id) => prefs.display_id = id,
            Self::Vsync(vsync) => prefs.vsync = vsync,
            Self::HideFloatingButton(hide) => prefs.hide_floating_button = hide,
            Self::ImmersiveKeys(enabled) => prefs.immersive_keys = enabled,
            Self::ConstantFps(enabled) => prefs.constant_fps = enabled,
            Self::AudioEnabled(enabled) => prefs.audio_enabled = enabled,
            Self::AudioVolumePercent(percent) => {
                prefs.audio_volume_percent = clamp_audio_volume_percent(percent);
            }
            Self::HostMuteEnabled(enabled) => prefs.host_mute_enabled = enabled,
        }
    }
}

struct ViewerPrefsStoreInner {
    data_dir: Option<PathBuf>,
    rev: u64,
    prefs: ViewerPrefs,
}

/// Thread-safe, revision-tracked preference store shared between the NSH panel
/// and the live viewer window/overlay so edits from either surface apply
/// immediately without echo loops and persist across restarts.
#[derive(Clone)]
pub struct ViewerPrefsStore {
    inner: Arc<Mutex<ViewerPrefsStoreInner>>,
    tx: watch::Sender<(u64, ViewerPrefs)>,
}

impl ViewerPrefsStore {
    pub fn open(data_dir: PathBuf) -> Self {
        let prefs = ViewerPrefs::load(&data_dir);
        let (tx, _) = watch::channel((0, prefs));
        Self {
            inner: Arc::new(Mutex::new(ViewerPrefsStoreInner {
                data_dir: Some(data_dir),
                rev: 0,
                prefs,
            })),
            tx,
        }
    }

    pub fn in_memory(initial: ViewerPrefs) -> Self {
        let initial = initial.normalized();
        let (tx, _) = watch::channel((0, initial));
        Self {
            inner: Arc::new(Mutex::new(ViewerPrefsStoreInner {
                data_dir: None,
                rev: 0,
                prefs: initial,
            })),
            tx,
        }
    }

    pub fn current(&self) -> ViewerPrefs {
        self.inner
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .prefs
    }

    pub fn current_with_rev(&self) -> (u64, ViewerPrefs) {
        let guard = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        (guard.rev, guard.prefs)
    }

    pub fn subscribe(&self) -> watch::Receiver<(u64, ViewerPrefs)> {
        self.tx.subscribe()
    }

    pub fn update(&self, mutate: impl FnOnce(&mut ViewerPrefs)) -> io::Result<(u64, ViewerPrefs)> {
        let mut guard = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        let mut next = guard.prefs;
        mutate(&mut next);
        next = next.normalized();
        if next == guard.prefs {
            return Ok((guard.rev, guard.prefs));
        }
        if let Some(dir) = guard.data_dir.as_deref() {
            next.save(dir)?;
        }
        guard.rev = guard.rev.saturating_add(1);
        guard.prefs = next;
        self.tx.send_replace((guard.rev, next));
        Ok((guard.rev, next))
    }

    pub fn apply_patch(&self, patch: ViewerPrefsPatch) -> io::Result<(u64, ViewerPrefs)> {
        self.update(|prefs| patch.apply(prefs))
    }

    pub fn set(&self, next: ViewerPrefs) -> io::Result<(u64, ViewerPrefs)> {
        self.update(|prefs| *prefs = next)
    }

    /// Viewer audio toggle (persisted and synchronized over wire via `StreamSettings`).
    pub fn audio_enabled(&self) -> bool {
        self.current().audio_enabled
    }

    pub fn set_audio_enabled(&self, enabled: bool) -> io::Result<(u64, ViewerPrefs)> {
        self.apply_patch(ViewerPrefsPatch::AudioEnabled(enabled))
    }

    /// Viewer-local playback volume percentage clamped to `{25, 50, 75, 100}` (never sent on wire).
    pub fn audio_volume_percent(&self) -> u8 {
        self.current().audio_volume_percent
    }

    pub fn set_audio_volume_percent(&self, percent: u8) -> io::Result<(u64, ViewerPrefs)> {
        self.apply_patch(ViewerPrefsPatch::AudioVolumePercent(percent))
    }

    /// Host-local mute-while-sharing toggle (never sent on wire).
    pub fn host_mute_enabled(&self) -> bool {
        self.current().host_mute_enabled
    }

    pub fn set_host_mute_enabled(&self, enabled: bool) -> io::Result<(u64, ViewerPrefs)> {
        self.apply_patch(ViewerPrefsPatch::HostMuteEnabled(enabled))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_prefs_defaults_match_spec() {
        let defaults = ViewerPrefs::default();
        assert_eq!(defaults.codec, Codec::Av1);
        assert_eq!(defaults.resolution_cap, EncodeResolutionCap::Original);
        assert_eq!(defaults.target_fps, TargetFps::Fps60);
        assert_eq!(defaults.max_bitrate, MaxBitrate::Mbps10);
        assert!(defaults.vsync);
        assert!(!defaults.hide_floating_button);
        assert!(!defaults.immersive_keys);
        assert!(!defaults.constant_fps);
        assert_eq!(defaults.host_display_mode, HostDisplayMode::KeepHost);
        assert_eq!(defaults.stream_settings(), StreamSettings::default());
    }

    #[test]
    fn viewer_prefs_atomic_save_reload_and_overwrite() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = ViewerPrefs {
            codec: Codec::Hevc,
            resolution_cap: EncodeResolutionCap::P1080,
            target_fps: TargetFps::Fps120,
            max_bitrate: MaxBitrate::Mbps30,
            vsync: false,
            hide_floating_button: true,
            immersive_keys: true,
            host_display_mode: HostDisplayMode::UseClient,
            display_id: Some(2),
            constant_fps: true,
            audio_enabled: false,
            audio_volume_percent: 50,
            host_mute_enabled: false,
        };
        first.save(dir.path()).expect("save first prefs");
        assert_eq!(ViewerPrefs::load(dir.path()), first);

        let second = ViewerPrefs {
            codec: Codec::H264,
            resolution_cap: EncodeResolutionCap::P720,
            target_fps: TargetFps::Fps30,
            max_bitrate: MaxBitrate::Auto,
            vsync: true,
            hide_floating_button: false,
            immersive_keys: false,
            host_display_mode: HostDisplayMode::KeepHost,
            display_id: None,
            constant_fps: false,
            audio_enabled: true,
            audio_volume_percent: 75,
            host_mute_enabled: true,
        };
        second.save(dir.path()).expect("overwrite prefs atomically");
        assert_eq!(ViewerPrefs::load(dir.path()), second);

        let entries: Vec<_> = fs::read_dir(dir.path())
            .expect("read_dir")
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0], VIEWER_PREFS_FILE_NAME);
    }

    #[test]
    fn viewer_prefs_corrupt_missing_and_partial_files_fallback_safely() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Missing file -> defaults
        assert_eq!(ViewerPrefs::load(dir.path()), ViewerPrefs::default());

        // Corrupt JSON -> defaults
        let path = ViewerPrefs::path_in(dir.path());
        fs::write(&path, b"{not-valid-json").expect("write corrupt");
        assert_eq!(ViewerPrefs::load(dir.path()), ViewerPrefs::default());

        // Wrong field types -> defaults
        fs::write(&path, br#"{"vsync": "nope", "codec": 123}"#).expect("write wrong types");
        assert_eq!(ViewerPrefs::load(dir.path()), ViewerPrefs::default());

        // Partial JSON -> specified fields preserved, missing fields default
        fs::write(&path, br#"{"vsync": false, "max_bitrate": "mbps20"}"#).expect("write partial");
        let loaded = ViewerPrefs::load(dir.path());
        assert!(!loaded.vsync);
        assert_eq!(loaded.max_bitrate, MaxBitrate::Mbps20);
        assert_eq!(loaded.codec, Codec::Av1);
        assert_eq!(loaded.resolution_cap, EncodeResolutionCap::Original);
        assert_eq!(loaded.target_fps, TargetFps::Fps60);
        assert!(!loaded.hide_floating_button);
        assert!(!loaded.immersive_keys, "older prefs files default to Immersive off");
        assert!(!loaded.constant_fps, "older prefs files default to Constant FPS off");
        assert_eq!(loaded.host_display_mode, HostDisplayMode::KeepHost);

        // Older files without `host_display_mode` keep loading with the default.
        fs::write(&path, br#"{"codec": "h264", "hide_floating_button": true}"#).expect("write legacy");
        let legacy = ViewerPrefs::load(dir.path());
        assert_eq!(legacy.codec, Codec::H264);
        assert_eq!(legacy.host_display_mode, HostDisplayMode::KeepHost);

        fs::write(&path, br#"{"host_display_mode": "use_client"}"#).expect("write use_client");
        assert_eq!(
            ViewerPrefs::load(dir.path()).host_display_mode,
            HostDisplayMode::UseClient
        );
    }

    #[test]
    fn viewer_prefs_store_persists_and_broadcasts_revisions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ViewerPrefsStore::open(dir.path().to_path_buf());
        let mut rx = store.subscribe();
        assert_eq!(store.current(), ViewerPrefs::default());

        let (rev1, updated) = store
            .update(|p| {
                p.codec = Codec::Hevc;
                p.vsync = false;
                p.hide_floating_button = true;
            })
            .expect("update store");
        assert_eq!(rev1, 1);
        assert_eq!(*rx.borrow_and_update(), (1, updated));

        // No-op update does not bump revision.
        let (rev_same, _) = store.set(updated).expect("noop set");
        assert_eq!(rev_same, 1);

        // Fresh store opened from disk restores persisted prefs.
        let reopened = ViewerPrefsStore::open(dir.path().to_path_buf());
        assert_eq!(reopened.current(), updated);
    }

    #[test]
    fn viewer_prefs_store_updates_before_subscribe_are_visible_to_late_subscribers() {
        let store = ViewerPrefsStore::in_memory(ViewerPrefs::default());
        // Update while there are zero active subscribers (e.g. before viewer opens).
        let (rev, updated) = store
            .update(|p| {
                p.codec = Codec::H264;
                p.vsync = false;
            })
            .expect("update without subscribers");
        assert_eq!(rev, 1);
        assert_eq!(updated.codec, Codec::H264);

        let mut late_rx = store.subscribe();
        assert_eq!(*late_rx.borrow_and_update(), (1, updated));
    }

    #[test]
    fn viewer_prefs_store_apply_patch_preserves_independent_fields() {
        let store = ViewerPrefsStore::in_memory(ViewerPrefs::default());
        store
            .apply_patch(ViewerPrefsPatch::Codec(Codec::Hevc))
            .expect("apply codec patch");
        store
            .apply_patch(ViewerPrefsPatch::ImmersiveKeys(true))
            .expect("apply immersive patch");
        store
            .apply_patch(ViewerPrefsPatch::Vsync(false))
            .expect("apply vsync patch");

        let current = store.current();
        assert_eq!(current.codec, Codec::Hevc);
        assert!(current.immersive_keys);
        assert!(!current.vsync);
    }

    #[test]
    fn audio_prefs_defaults_clamping_and_persistence() {
        let dir = tempfile::tempdir().expect("tempdir");
        let defaults = ViewerPrefs::default();
        assert!(defaults.audio_enabled);
        assert_eq!(defaults.audio_volume_percent, 100);
        assert!(defaults.host_mute_enabled);
        assert!(defaults.stream_settings().audio_enabled);

        assert_eq!(clamp_audio_volume_percent(0), 25);
        assert_eq!(clamp_audio_volume_percent(25), 25);
        assert_eq!(clamp_audio_volume_percent(37), 25);
        assert_eq!(clamp_audio_volume_percent(38), 50);
        assert_eq!(clamp_audio_volume_percent(50), 50);
        assert_eq!(clamp_audio_volume_percent(63), 75);
        assert_eq!(clamp_audio_volume_percent(75), 75);
        assert_eq!(clamp_audio_volume_percent(88), 100);
        assert_eq!(clamp_audio_volume_percent(255), 100);

        fs::write(
            dir.path().join(VIEWER_PREFS_FILE_NAME),
            r#"{"audio_enabled":false,"audio_volume_percent":64,"host_mute_enabled":false}"#,
        )
        .expect("write audio prefs");
        let loaded = ViewerPrefs::load(dir.path());
        assert!(!loaded.audio_enabled);
        assert_eq!(loaded.audio_volume_percent, 75);
        assert!(!loaded.host_mute_enabled);
        assert!(!loaded.stream_settings().audio_enabled);

        let store = ViewerPrefsStore::open(dir.path().to_path_buf());
        let (_rev, saved) = store
            .apply_patch(ViewerPrefsPatch::AudioVolumePercent(12))
            .expect("patch volume");
        assert_eq!(saved.audio_volume_percent, 25);
        let (_rev, saved) = store
            .apply_patch(ViewerPrefsPatch::AudioEnabled(true))
            .expect("patch audio_enabled");
        assert!(saved.audio_enabled);
        let (_rev, saved) = store
            .apply_patch(ViewerPrefsPatch::HostMuteEnabled(true))
            .expect("patch host_mute_enabled");
        assert!(saved.host_mute_enabled);
        assert_eq!(ViewerPrefs::load(dir.path()), saved);

        // Local-only prefs (`audio_volume_percent`, `host_mute_enabled`) are preserved
        // when applying wire `StreamSettings`, while wire `audio_enabled` updates cleanly.
        let mut wire_settings = saved.stream_settings();
        assert!(wire_settings.audio_enabled);
        wire_settings.audio_enabled = false;
        let merged = saved.with_stream_settings(wire_settings);
        assert!(!merged.audio_enabled);
        assert_eq!(merged.audio_volume_percent, 25);
        assert!(merged.host_mute_enabled);

        // Store convenience getters/setters persist clamped values across restarts.
        store.set_audio_enabled(false).expect("disable audio");
        store
            .set_audio_volume_percent(63)
            .expect("clamp volume to 75");
        store
            .set_host_mute_enabled(false)
            .expect("disable host mute");
        let reloaded = ViewerPrefsStore::open(dir.path().to_path_buf());
        assert!(!reloaded.audio_enabled());
        assert_eq!(reloaded.audio_volume_percent(), 75);
        assert!(!reloaded.host_mute_enabled());
    }

    #[test]
    fn failed_save_does_not_mutate_memory_or_notify_subscribers_and_retry_persists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let blocker = dir.path().join("blocked-data-dir");
        fs::write(&blocker, b"not a directory").expect("create blocking file");

        let store = ViewerPrefsStore::open(blocker.clone());
        let mut rx = store.subscribe();
        let initial = ViewerPrefs::default();
        assert_eq!(store.current_with_rev(), (0, initial));

        // Save must fail because `blocker` is a regular file, not a directory.
        let _err = store
            .set_audio_enabled(false)
            .expect_err("save to file-backed data_dir path must fail");

        // In-memory prefs, revision, and subscribers must remain completely untouched.
        assert_eq!(store.current_with_rev(), (0, initial));
        assert!(store.audio_enabled());
        assert!(!rx.has_changed().expect("watch channel open"));
        assert_eq!(*rx.borrow(), (0, initial));

        // Clearing the disk failure and retrying the exact same update must NOT
        // short-circuit as unchanged, and must persist and publish rev 1.
        fs::remove_file(&blocker).expect("remove blocking file");
        let (rev, saved) = store
            .set_audio_enabled(false)
            .expect("retry after clearing disk error succeeds");
        assert_eq!(rev, 1);
        assert!(!saved.audio_enabled);
        assert_eq!(store.current_with_rev(), (1, saved));
        assert!(rx.has_changed().expect("subscriber notified on persisted write"));
        assert_eq!(*rx.borrow_and_update(), (1, saved));
        assert_eq!(ViewerPrefs::load(&blocker), saved);
    }
}

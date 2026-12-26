//! Persisted desktop-stream viewer preferences and bidirectional sync store.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

pub use miocube_types::desktop_stream::{
    AUDIO_VOLUME_STEPS, PeerStreamCaps, PeerStreamCapsPatch, VIEWER_PREFS_FILE_NAME, ViewerPrefs,
    ViewerPrefsEditId, ViewerPrefsEdits, ViewerPrefsPatch, clamp_audio_volume_percent,
};

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct PersistedViewerPrefs {
    #[serde(flatten)]
    global: ViewerPrefs,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    peer_caps: BTreeMap<String, PeerStreamCaps>,
}

fn normalize_peer_key(peer_id: &str) -> String {
    peer_id.trim().to_ascii_lowercase()
}

fn normalize_peer_caps_map(
    raw: BTreeMap<String, PeerStreamCaps>,
) -> BTreeMap<String, PeerStreamCaps> {
    let mut out = BTreeMap::new();
    for (peer, caps) in raw {
        let key = normalize_peer_key(&peer);
        if key.is_empty() {
            continue;
        }
        let caps = caps.normalized();
        if !caps.is_empty() {
            out.insert(key, caps);
        }
    }
    out
}

/// Normalizes global preferences while preserving `TargetFps::Custom(_)` /
/// `MaxBitrate::CustomMbps(_)` whenever at least one peer configures a custom
/// upper slot (individual sessions still clamp via `ViewerPrefs::with_peer_caps`).
fn normalize_global_for_store(
    mut global: ViewerPrefs,
    peer_caps: &BTreeMap<String, PeerStreamCaps>,
) -> ViewerPrefs {
    use miocube_types::desktop_stream::{
        MaxBitrate, TargetFps, normalize_custom_max_bitrate_mbps, normalize_custom_max_fps,
    };

    global.audio_volume_percent = clamp_audio_volume_percent(global.audio_volume_percent);
    global.orb_x_bps = global.orb_x_bps.map(ViewerPrefs::clamp_orb_bps);
    global.orb_y_bps = global.orb_y_bps.map(ViewerPrefs::clamp_orb_bps);
    global.custom_max_fps = normalize_custom_max_fps(global.custom_max_fps);
    global.custom_max_bitrate_mbps =
        normalize_custom_max_bitrate_mbps(global.custom_max_bitrate_mbps);

    let any_peer_custom_fps = peer_caps.values().any(|c| c.custom_max_fps.is_some());
    let any_peer_custom_bitrate = peer_caps
        .values()
        .any(|c| c.custom_max_bitrate_mbps.is_some());

    global.target_fps = match (global.target_fps, global.custom_max_fps) {
        (TargetFps::Custom(_), Some(custom)) => TargetFps::Custom(custom),
        (TargetFps::Custom(v), None) if any_peer_custom_fps => TargetFps::Custom(v).normalized(),
        (TargetFps::Custom(_), None) => TargetFps::Fps120,
        (other, _) => other.normalized(),
    };
    global.max_bitrate = match (global.max_bitrate, global.custom_max_bitrate_mbps) {
        (MaxBitrate::CustomMbps(_), Some(custom)) => MaxBitrate::CustomMbps(custom),
        (MaxBitrate::CustomMbps(v), None) if any_peer_custom_bitrate => {
            MaxBitrate::CustomMbps(v).normalized()
        }
        (MaxBitrate::CustomMbps(_), None) => MaxBitrate::Mbps50,
        (other, _) => other.normalized(),
    };
    global
}

fn write_prefs_bytes_atomic(data_dir: &Path, bytes: &[u8]) -> io::Result<()> {
    fs::create_dir_all(data_dir)?;
    let path = ViewerPrefs::path_in(data_dir);
    #[cfg(windows)]
    if !crate::windows_service::config::is_protected_machine_path(&path)? {
        return write_user_private_atomic(data_dir, &path, bytes);
    }
    crate::native_files::write_private_atomic(&path, bytes)
}

fn load_persisted_viewer_prefs(data_dir: &Path) -> (ViewerPrefs, BTreeMap<String, PeerStreamCaps>) {
    let path = ViewerPrefs::path_in(data_dir);
    let Ok(bytes) = fs::read(&path) else {
        return (ViewerPrefs::default(), BTreeMap::new());
    };
    let Ok(persisted) = serde_json::from_slice::<PersistedViewerPrefs>(&bytes) else {
        return (ViewerPrefs::default(), BTreeMap::new());
    };
    let peer_caps = normalize_peer_caps_map(persisted.peer_caps);
    let global = normalize_global_for_store(persisted.global, &peer_caps);
    (global, peer_caps)
}

fn save_persisted_viewer_prefs(
    global: &ViewerPrefs,
    peer_caps: &BTreeMap<String, PeerStreamCaps>,
    data_dir: &Path,
) -> io::Result<()> {
    let normalized_caps = normalize_peer_caps_map(peer_caps.clone());
    let envelope = PersistedViewerPrefs {
        global: normalize_global_for_store(*global, &normalized_caps),
        peer_caps: normalized_caps,
    };
    let mut bytes = serde_json::to_vec_pretty(&envelope).map_err(io::Error::other)?;
    bytes.push(b'\n');
    write_prefs_bytes_atomic(data_dir, &bytes)
}

/// Persists normalized preferences atomically with private file permissions.
pub fn save_viewer_prefs(prefs: &ViewerPrefs, data_dir: &Path) -> io::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(&prefs.normalized()).map_err(io::Error::other)?;
    bytes.push(b'\n');
    write_prefs_bytes_atomic(data_dir, &bytes)
}

#[cfg(windows)]
fn write_user_private_atomic(dir: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    use crate::native_files::account_private::{self, Lifetime};
    use std::io::Write;

    let temporary = dir.join(format!(".mio-{:032x}", rand::random::<u128>()));
    let mut file = account_private::create(&temporary, Lifetime::Named)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        crate::native_files::replace_file(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

struct ViewerPrefsStoreInner {
    data_dir: Option<PathBuf>,
    rev: u64,
    prefs: ViewerPrefs,
    peer_caps: BTreeMap<String, PeerStreamCaps>,
    root_tx: Arc<watch::Sender<(u64, ViewerPrefs)>>,
    peer_watchers: Vec<(String, Weak<watch::Sender<(u64, ViewerPrefs)>>)>,
}

impl ViewerPrefsStoreInner {
    fn effective_for_peer_locked(&self, peer_id: Option<&str>) -> ViewerPrefs {
        let caps = peer_id
            .map(normalize_peer_key)
            .filter(|key| !key.is_empty())
            .and_then(|key| self.peer_caps.get(&key).copied())
            .unwrap_or_default();
        self.prefs.with_peer_caps(caps)
    }

    fn notify_peer_watchers(&mut self, only_peer: Option<&str>) {
        let rev = self.rev;
        let prefs = self.prefs;
        let peer_caps = &self.peer_caps;
        self.peer_watchers.retain(|(peer_key, weak)| {
            let Some(sender) = weak.upgrade() else {
                return false;
            };
            if only_peer.is_none_or(|target| peer_key.as_str() == target) {
                let caps = peer_caps.get(peer_key.as_str()).copied().unwrap_or_default();
                sender.send_replace((rev, prefs.with_peer_caps(caps)));
            }
            true
        });
    }
}

/// Thread-safe, revision-tracked preference store shared between the NSH panel
/// and the live viewer window/overlay so edits from either surface apply
/// immediately without echo loops and persist across restarts.
#[derive(Clone)]
pub struct ViewerPrefsStore {
    inner: Arc<Mutex<ViewerPrefsStoreInner>>,
    persistence: Arc<tokio::sync::Mutex<()>>,
    tx: Arc<watch::Sender<(u64, ViewerPrefs)>>,
    scoped_peer: Option<String>,
}

impl ViewerPrefsStore {
    pub fn open(data_dir: PathBuf) -> Self {
        let (prefs, peer_caps) = load_persisted_viewer_prefs(&data_dir);
        let (tx, _) = watch::channel((0, prefs));
        let root_tx = Arc::new(tx);
        Self {
            persistence: Arc::default(),
            inner: Arc::new(Mutex::new(ViewerPrefsStoreInner {
                data_dir: Some(data_dir),
                rev: 0,
                prefs,
                peer_caps,
                root_tx: root_tx.clone(),
                peer_watchers: Vec::new(),
            })),
            tx: root_tx,
            scoped_peer: None,
        }
    }

    pub fn in_memory(initial: ViewerPrefs) -> Self {
        let initial = initial.normalized();
        let (tx, _) = watch::channel((0, initial));
        let root_tx = Arc::new(tx);
        Self {
            persistence: Arc::default(),
            inner: Arc::new(Mutex::new(ViewerPrefsStoreInner {
                data_dir: None,
                rev: 0,
                prefs: initial,
                peer_caps: BTreeMap::new(),
                root_tx: root_tx.clone(),
                peer_watchers: Vec::new(),
            })),
            tx: root_tx,
            scoped_peer: None,
        }
    }

    /// Returns a lightweight view of this store projected onto `peer_id`'s
    /// `PeerStreamCaps`. Subscribers on the returned store automatically wake
    /// when either global preferences or `peer_id`'s caps change, and edits
    /// applied through it preserve `peer_caps` on disk without leaking custom
    /// caps into global defaults or other peers.
    pub fn for_peer(&self, peer_id: &str) -> Self {
        let key = normalize_peer_key(peer_id);
        let mut guard = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        guard.peer_watchers.retain(|(_, w)| w.strong_count() > 0);
        if let Some(existing) = guard
            .peer_watchers
            .iter()
            .find(|(k, _)| *k == key)
            .and_then(|(_, w)| w.upgrade())
        {
            return Self {
                inner: self.inner.clone(),
                persistence: self.persistence.clone(),
                tx: existing,
                scoped_peer: Some(key),
            };
        }
        let projected = guard.effective_for_peer_locked(Some(&key));
        let (tx, _) = watch::channel((guard.rev, projected));
        let tx = Arc::new(tx);
        guard.peer_watchers.push((key.clone(), Arc::downgrade(&tx)));
        Self {
            inner: self.inner.clone(),
            persistence: self.persistence.clone(),
            tx,
            scoped_peer: Some(key),
        }
    }

    // The watch value is the last durable revision. Readers never queue
    // behind a file replacement on the writer mutex.
    pub fn current(&self) -> ViewerPrefs {
        self.tx.borrow().1
    }

    pub fn current_with_rev(&self) -> (u64, ViewerPrefs) {
        *self.tx.borrow()
    }

    pub fn peer_caps(&self, peer_id: &str) -> PeerStreamCaps {
        let key = normalize_peer_key(peer_id);
        if key.is_empty() {
            return PeerStreamCaps::default();
        }
        self.inner
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .peer_caps
            .get(&key)
            .copied()
            .unwrap_or_default()
    }

    pub fn all_peer_caps(&self) -> BTreeMap<String, PeerStreamCaps> {
        self.inner
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .peer_caps
            .clone()
    }

    pub fn effective_for_peer(&self, peer_id: Option<&str>) -> ViewerPrefs {
        let guard = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        guard.effective_for_peer_locked(peer_id)
    }

    pub fn apply_peer_caps_patch(
        &self,
        peer_id: &str,
        patch: PeerStreamCapsPatch,
    ) -> io::Result<(u64, PeerStreamCaps)> {
        let key = normalize_peer_key(peer_id);
        let mut guard = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        if key.is_empty() {
            return Ok((guard.rev, PeerStreamCaps::default()));
        }
        let current = guard.peer_caps.get(&key).copied().unwrap_or_default();
        let mut updated = current;
        patch.apply(&mut updated);
        let updated = updated.normalized();
        if updated == current {
            return Ok((guard.rev, updated));
        }
        let mut next_peer_caps = guard.peer_caps.clone();
        if updated.is_empty() {
            next_peer_caps.remove(&key);
        } else {
            next_peer_caps.insert(key.clone(), updated);
        }
        let next_global = normalize_global_for_store(guard.prefs, &next_peer_caps);
        if let Some(dir) = guard.data_dir.as_deref() {
            save_persisted_viewer_prefs(&next_global, &next_peer_caps, dir)?;
        }
        guard.rev = guard.rev.saturating_add(1);
        let global_changed = next_global != guard.prefs;
        guard.prefs = next_global;
        guard.peer_caps = next_peer_caps;
        if global_changed {
            guard.root_tx.send_replace((guard.rev, guard.prefs));
        }
        guard.notify_peer_watchers(if global_changed { None } else { Some(&key) });
        Ok((guard.rev, updated))
    }

    pub async fn apply_peer_caps_patch_async(
        &self,
        peer_id: &str,
        patch: PeerStreamCapsPatch,
    ) -> io::Result<(u64, PeerStreamCaps)> {
        let store = self.clone();
        let peer = peer_id.to_owned();
        let permit = self.persistence.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            store.apply_peer_caps_patch(&peer, patch)
        })
        .await
        .map_err(io::Error::other)?
    }

    pub async fn apply_patch_async(
        &self,
        patch: ViewerPrefsPatch,
    ) -> io::Result<(u64, ViewerPrefs)> {
        self.update_async(move |prefs| patch.apply(prefs)).await
    }

    /// The edit identity survives a no-op, persistence failure or join error.
    pub async fn save_edit(
        &self,
        id: ViewerPrefsEditId,
        patch: ViewerPrefsPatch,
    ) -> (ViewerPrefsEditId, io::Result<(u64, ViewerPrefs)>) {
        (id, self.apply_patch_async(patch).await)
    }

    #[cfg(any(windows, test))]
    pub(super) async fn adopt_display(
        &self,
        expected: Option<u32>,
        active: u32,
        available: Vec<u32>,
    ) -> io::Result<(u64, ViewerPrefs)> {
        self.update_async(move |prefs| {
            // Compare inside the same critical section as atomic replacement.
            // A newer panel pick wins unless this topology proves it is gone.
            if prefs.display_id == expected
                || prefs
                    .display_id
                    .is_some_and(|id| !available.is_empty() && !available.contains(&id))
            {
                prefs.display_id = Some(active);
            }
        })
        .await
    }

    async fn update_async(
        &self,
        mutate: impl FnOnce(&mut ViewerPrefs) + Send + 'static,
    ) -> io::Result<(u64, ViewerPrefs)> {
        let store = self.clone();
        let permit = self.persistence.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || {
            // Retain order even if the submitting view closes during sync_all.
            let _permit = permit;
            store.update(mutate)
        })
        .await
        .map_err(io::Error::other)?
    }

    pub fn subscribe(&self) -> watch::Receiver<(u64, ViewerPrefs)> {
        self.tx.subscribe()
    }

    pub fn update(&self, mutate: impl FnOnce(&mut ViewerPrefs)) -> io::Result<(u64, ViewerPrefs)> {
        let mut guard = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        let (next_global, unchanged_view, changed) = match self.scoped_peer.as_deref() {
            Some(peer_key) => {
                let before_view = guard.effective_for_peer_locked(Some(peer_key));
                let mut working = before_view;
                mutate(&mut working);
                let after_view = working.normalized();
                if after_view == before_view {
                    return Ok((guard.rev, before_view));
                }
                let mut merged = after_view;
                // Keep per-peer caps scoped to `peer_caps`; never copy them back into global fields.
                merged.custom_max_fps = guard.prefs.custom_max_fps;
                merged.custom_max_bitrate_mbps = guard.prefs.custom_max_bitrate_mbps;
                // Unrelated edits while viewing a default peer should not clobber a custom
                // FPS/bitrate selection saved for another peer that does support higher caps.
                if after_view.target_fps == before_view.target_fps {
                    merged.target_fps = guard.prefs.target_fps;
                }
                if after_view.max_bitrate == before_view.max_bitrate {
                    merged.max_bitrate = guard.prefs.max_bitrate;
                }
                let next_global = normalize_global_for_store(merged, &guard.peer_caps);
                let changed = next_global != guard.prefs;
                (next_global, after_view, changed)
            }
            None => {
                let mut next = guard.prefs;
                mutate(&mut next);
                let next_global = normalize_global_for_store(next, &guard.peer_caps);
                let changed = next_global != guard.prefs;
                (next_global, next_global, changed)
            }
        };
        if !changed {
            return Ok((guard.rev, unchanged_view));
        }
        if let Some(dir) = guard.data_dir.as_deref() {
            save_persisted_viewer_prefs(&next_global, &guard.peer_caps, dir)?;
        }
        guard.rev = guard.rev.saturating_add(1);
        guard.prefs = next_global;
        guard.root_tx.send_replace((guard.rev, guard.prefs));
        guard.notify_peer_watchers(None);
        let published = match self.scoped_peer.as_deref() {
            Some(peer_key) => guard.effective_for_peer_locked(Some(peer_key)),
            None => guard.prefs,
        };
        Ok((guard.rev, published))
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
    use crate::desktop_stream::{
        Codec, EncodeResolutionCap, HostDisplayMode, MaxBitrate, StreamSettings, TargetFps,
    };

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
        assert!(!defaults.osd_enabled);
        assert_eq!(defaults.orb_x_bps, None);
        assert_eq!(defaults.orb_y_bps, None);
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
            osd_enabled: true,
            orb_x_bps: Some(2_500),
            orb_y_bps: Some(7_500),
            custom_max_fps: Some(160),
            custom_max_bitrate_mbps: Some(150),
        };
        save_viewer_prefs(&first, dir.path()).expect("save first prefs");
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
            osd_enabled: false,
            orb_x_bps: None,
            orb_y_bps: None,
            custom_max_fps: None,
            custom_max_bitrate_mbps: None,
        };
        save_viewer_prefs(&second, dir.path()).expect("overwrite prefs atomically");
        assert_eq!(ViewerPrefs::load(dir.path()), second);

        let entries: Vec<_> = fs::read_dir(dir.path())
            .expect("read_dir")
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0], VIEWER_PREFS_FILE_NAME);
    }

    #[cfg(windows)]
    #[test]
    fn viewer_prefs_replacement_is_account_private_and_failed_publish_keeps_it() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = ViewerPrefs::path_in(dir.path());
        fs::write(&path, b"old preferences").unwrap();
        save_viewer_prefs(&ViewerPrefs::default(), dir.path()).unwrap();
        let bytes = fs::read(&path).unwrap();

        // Deny delete sharing so the next save reaches publication and cannot rename.
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        crate::native_files::account_private::assert_private(&held);
        let changed = ViewerPrefs {
            vsync: false,
            ..ViewerPrefs::default()
        };
        assert!(save_viewer_prefs(&changed, dir.path()).is_err());
        drop(held);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn viewer_prefs_replaces_public_file_with_private_file_in_shared_directory() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared");
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o755)).unwrap();
        let path = ViewerPrefs::path_in(&shared);
        fs::write(&path, b"{}").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        save_viewer_prefs(&ViewerPrefs::default(), &shared).unwrap();
        assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o077, 0);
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
        assert!(
            !loaded.immersive_keys,
            "older prefs files default to Immersive off"
        );
        assert!(
            !loaded.constant_fps,
            "older prefs files default to Constant FPS off"
        );
        assert_eq!(loaded.host_display_mode, HostDisplayMode::KeepHost);

        // Older files without `host_display_mode` keep loading with the default.
        fs::write(&path, br#"{"codec": "h264", "hide_floating_button": true}"#)
            .expect("write legacy");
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
        assert!(
            rx.has_changed()
                .expect("subscriber notified on persisted write")
        );
        assert_eq!(*rx.borrow_and_update(), (1, saved));
        assert_eq!(ViewerPrefs::load(&blocker), saved);
    }

    #[tokio::test]
    async fn edits_settle_even_on_failure_and_no_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blocked");
        let store = ViewerPrefsStore::open(path.clone());
        fs::write(&path, b"not a directory").unwrap();
        let mut edits = ViewerPrefsEdits::default();
        let patch = ViewerPrefsPatch::Vsync(false);
        let first = edits.begin(patch);
        let later = edits.begin(ViewerPrefsPatch::AudioEnabled(false));
        let (id, result) = store.save_edit(first, patch).await;
        assert!(result.is_err());
        edits.settle(id);
        let effective = edits.effective(store.current());
        assert!(effective.vsync && !effective.audio_enabled);
        edits.settle(later);
        fs::remove_file(&path).unwrap();
        for _ in 0..2 {
            let (id, saved) = store.save_edit(edits.begin(patch), patch).await;
            assert_eq!(saved.unwrap().0, 1);
            edits.settle(id);
        }
        assert!(!ViewerPrefsStore::open(path).current().vsync);
    }

    #[tokio::test]
    async fn topology_cannot_overwrite_an_unread_available_selection() {
        let dir = tempfile::tempdir().unwrap();
        let store = ViewerPrefsStore::open(dir.path().into());
        store
            .apply_patch(ViewerPrefsPatch::DisplayId(Some(2)))
            .unwrap();
        let mut watch = store.subscribe();
        store
            .apply_patch_async(ViewerPrefsPatch::DisplayId(Some(3)))
            .await
            .unwrap();
        let snapshot = store.adopt_display(Some(2), 1, vec![1, 3]).await.unwrap();
        assert_eq!(snapshot.1.display_id, Some(3));
        assert_eq!(*watch.borrow_and_update(), snapshot);
        assert_eq!(ViewerPrefs::load(dir.path()).display_id, Some(3));
        let fallback = store.adopt_display(Some(2), 1, vec![1]).await.unwrap();
        assert_eq!(fallback.1.display_id, Some(1));
    }

    #[test]
    fn osd_and_orb_position_prefs_clamp_and_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ViewerPrefsStore::open(dir.path().to_path_buf());
        assert!(!store.current().osd_enabled);
        assert_eq!(store.current().orb_x_bps, None);
        assert_eq!(store.current().orb_y_bps, None);

        let (rev1, saved_osd) = store
            .apply_patch(ViewerPrefsPatch::OsdEnabled(true))
            .expect("persist osd_enabled");
        assert_eq!(rev1, 1);
        assert!(saved_osd.osd_enabled);
        assert_eq!(ViewerPrefs::load(dir.path()), saved_osd);

        // Out-of-range basis points (> 10_000) must clamp to 10_000 while keeping independent fields.
        let (rev2, saved_orb) = store
            .apply_patch(ViewerPrefsPatch::OrbPosition {
                x_bps: 15_000,
                y_bps: 4_321,
            })
            .expect("persist clamped orb position");
        assert_eq!(rev2, 2);
        assert!(saved_orb.osd_enabled);
        assert_eq!(saved_orb.orb_x_bps, Some(10_000));
        assert_eq!(saved_orb.orb_y_bps, Some(4_321));

        let (rev3, saved_bounds) = store
            .apply_patch(ViewerPrefsPatch::OrbPosition {
                x_bps: 0,
                y_bps: u16::MAX,
            })
            .expect("persist boundary orb position");
        assert_eq!(rev3, 3);
        assert_eq!(saved_bounds.orb_x_bps, Some(0));
        assert_eq!(saved_bounds.orb_y_bps, Some(10_000));
        assert!(saved_bounds.osd_enabled);

        // Reopening from disk preserves OSD and clamped orb coordinates without loss.
        let reopened = ViewerPrefsStore::open(dir.path().to_path_buf());
        assert_eq!(reopened.current(), saved_bounds);

        // Local OSD/orb fields do not leak into wire StreamSettings and survive with_stream_settings.
        let merged = saved_bounds.with_stream_settings(StreamSettings::with_codec(Codec::H264));
        assert_eq!(merged.codec, Codec::H264);
        assert!(merged.osd_enabled);
        assert_eq!(merged.orb_x_bps, Some(0));
        assert_eq!(merged.orb_y_bps, Some(10_000));

        // Raw JSON with out-of-range orb coordinates clamps cleanly on load.
        fs::write(
            ViewerPrefs::path_in(dir.path()),
            br#"{"osd_enabled":true,"orb_x_bps":25000,"orb_y_bps":10001}"#,
        )
        .expect("write raw out-of-range json");
        let clamped_load = ViewerPrefs::load(dir.path());
        assert!(clamped_load.osd_enabled);
        assert_eq!(clamped_load.orb_x_bps, Some(10_000));
        assert_eq!(clamped_load.orb_y_bps, Some(10_000));
    }

    #[tokio::test]
    async fn peer_caps_backward_compat_round_trip_cleanup_and_cross_peer_clamping() {
        let dir = tempfile::tempdir().expect("tempdir");

        // 1. Legacy JSON without `peer_caps` (even with residual top-level custom fields)
        // loads cleanly, while `effective_for_peer` projects strictly from `peer_caps`
        // and clamps default peers back to 120 FPS / 50M.
        fs::write(
            ViewerPrefs::path_in(dir.path()),
            br#"{"codec":"hevc","custom_max_fps":160,"custom_max_bitrate_mbps":150,"target_fps":{"custom":160},"max_bitrate":{"custom_mbps":150}}"#,
        )
        .expect("write legacy json");
        let legacy_store = ViewerPrefsStore::open(dir.path().to_path_buf());
        assert_eq!(legacy_store.current().codec, Codec::Hevc);
        assert!(legacy_store.all_peer_caps().is_empty());
        let projected_default = legacy_store.effective_for_peer(Some("peer-default"));
        assert_eq!(projected_default.codec, Codec::Hevc);
        assert_eq!(projected_default.custom_max_fps, None);
        assert_eq!(projected_default.custom_max_bitrate_mbps, None);
        assert_eq!(projected_default.target_fps, TargetFps::Fps120);
        assert_eq!(projected_default.max_bitrate, MaxBitrate::Mbps50);

        // 2. Per-peer 240 FPS / 200M persistence round-trip with key normalization.
        let dir2 = tempfile::tempdir().expect("tempdir2");
        let store = ViewerPrefsStore::open(dir2.path().to_path_buf());
        let peer_a = "  Peer-HighRefresh-A  ";
        let peer_b = "peer-default-b";

        let scoped_a = store.for_peer(peer_a);
        let scoped_b = store.for_peer(peer_b);
        let mut rx_a = scoped_a.subscribe();
        let mut rx_b = scoped_b.subscribe();

        let (rev1, caps1) = store
            .apply_peer_caps_patch_async(peer_a, PeerStreamCapsPatch::CustomMaxFps(Some(240)))
            .await
            .expect("set peer_a custom fps");
        assert_eq!(rev1, 1);
        assert_eq!(caps1.custom_max_fps, Some(240));
        assert_eq!(caps1.custom_max_bitrate_mbps, None);
        assert!(rx_a.has_changed().expect("rx_a open"));
        assert_eq!(rx_a.borrow_and_update().1.custom_max_fps, Some(240));
        assert!(
            !rx_b.has_changed().expect("rx_b open"),
            "updating peer_a caps must not wake peer_b watcher"
        );

        let (rev2, caps2) = store
            .apply_peer_caps_patch_async(
                "peer-highrefresh-a",
                PeerStreamCapsPatch::CustomMaxBitrateMbps(Some(200)),
            )
            .await
            .expect("set peer_a custom bitrate");
        assert_eq!(rev2, 2);
        assert_eq!(
            caps2,
            PeerStreamCaps {
                custom_max_fps: Some(240),
                custom_max_bitrate_mbps: Some(200),
            }
        );
        assert_eq!(store.peer_caps("PEER-HIGHREFRESH-A"), caps2);
        assert_eq!(store.peer_caps(peer_b), PeerStreamCaps::default());

        // Selecting 240 FPS / 200M inside peer_a's scoped session persists without wiping peer_caps.
        let (_, saved_a) = scoped_a
            .apply_patch_async(ViewerPrefsPatch::TargetFps(TargetFps::Custom(240)))
            .await
            .expect("select 240fps on peer_a");
        assert_eq!(saved_a.target_fps, TargetFps::Custom(240));
        assert_eq!(saved_a.custom_max_fps, Some(240));
        let (_, saved_a) = scoped_a
            .apply_patch_async(ViewerPrefsPatch::MaxBitrate(MaxBitrate::CustomMbps(200)))
            .await
            .expect("select 200m on peer_a");
        assert_eq!(saved_a.max_bitrate, MaxBitrate::CustomMbps(200));
        assert_eq!(saved_a.custom_max_bitrate_mbps, Some(200));

        // Unrelated global edit on peer_b must preserve peer_caps and peer_a's custom selection.
        let (_, saved_b) = scoped_b
            .apply_patch_async(ViewerPrefsPatch::Codec(Codec::Hevc))
            .await
            .expect("change codec while viewing peer_b");
        assert_eq!(saved_b.codec, Codec::Hevc);
        assert_eq!(saved_b.custom_max_fps, None);
        assert_eq!(saved_b.custom_max_bitrate_mbps, None);
        assert_eq!(saved_b.target_fps, TargetFps::Fps120);
        assert_eq!(saved_b.max_bitrate, MaxBitrate::Mbps50);

        // Reload from disk and verify cross-peer projection.
        let reopened = ViewerPrefsStore::open(dir2.path().to_path_buf());
        assert_eq!(reopened.peer_caps("peer-highrefresh-a"), caps2);
        assert_eq!(reopened.all_peer_caps().len(), 1);
        let eff_a = reopened.effective_for_peer(Some("PEER-HIGHREFRESH-A"));
        assert_eq!(eff_a.codec, Codec::Hevc);
        assert_eq!(eff_a.custom_max_fps, Some(240));
        assert_eq!(eff_a.custom_max_bitrate_mbps, Some(200));
        assert_eq!(eff_a.target_fps, TargetFps::Custom(240));
        assert_eq!(eff_a.max_bitrate, MaxBitrate::CustomMbps(200));

        let eff_b = reopened.effective_for_peer(Some(peer_b));
        assert_eq!(eff_b.codec, Codec::Hevc);
        assert_eq!(eff_b.custom_max_fps, None);
        assert_eq!(eff_b.custom_max_bitrate_mbps, None);
        assert_eq!(eff_b.target_fps, TargetFps::Fps120);
        assert_eq!(eff_b.max_bitrate, MaxBitrate::Mbps50);

        let eff_none = reopened.effective_for_peer(None);
        assert_eq!(eff_none.custom_max_fps, None);
        assert_eq!(eff_none.custom_max_bitrate_mbps, None);
        assert_eq!(eff_none.target_fps, TargetFps::Fps120);
        assert_eq!(eff_none.max_bitrate, MaxBitrate::Mbps50);

        // 3. Clearing back to default removes the empty key from memory and disk JSON.
        reopened
            .apply_peer_caps_patch_async("peer-highrefresh-a", PeerStreamCapsPatch::CustomMaxFps(None))
            .await
            .expect("clear fps cap");
        reopened
            .apply_peer_caps_patch_async(
                "peer-highrefresh-a",
                PeerStreamCapsPatch::CustomMaxBitrateMbps(None),
            )
            .await
            .expect("clear bitrate cap");
        assert!(reopened.all_peer_caps().is_empty());
        assert_eq!(
            reopened.peer_caps("peer-highrefresh-a"),
            PeerStreamCaps::default()
        );
        let raw_json =
            fs::read_to_string(ViewerPrefs::path_in(dir2.path())).expect("read persisted json");
        assert!(
            !raw_json.contains("\"peer_caps\""),
            "empty peer_caps map must be omitted on disk: {raw_json}"
        );
        let eff_a_after_clear = reopened.effective_for_peer(Some("peer-highrefresh-a"));
        assert_eq!(eff_a_after_clear.target_fps, TargetFps::Fps120);
        assert_eq!(eff_a_after_clear.max_bitrate, MaxBitrate::Mbps50);
    }
}

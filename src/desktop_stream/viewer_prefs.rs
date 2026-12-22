//! Persisted desktop-stream viewer preferences and bidirectional sync store.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use tokio::sync::watch;

pub use miocube_types::desktop_stream::{
    AUDIO_VOLUME_STEPS, VIEWER_PREFS_FILE_NAME, ViewerPrefs, ViewerPrefsEditId, ViewerPrefsEdits,
    ViewerPrefsPatch, clamp_audio_volume_percent,
};

/// Persists normalized preferences atomically with private file permissions.
pub fn save_viewer_prefs(prefs: &ViewerPrefs, data_dir: &Path) -> io::Result<()> {
    fs::create_dir_all(data_dir)?;
    let mut bytes = serde_json::to_vec_pretty(&prefs.normalized()).map_err(io::Error::other)?;
    bytes.push(b'\n');
    let path = ViewerPrefs::path_in(data_dir);
    #[cfg(windows)]
    if !crate::windows_service::config::is_protected_machine_path(&path)? {
        return write_user_private_atomic(data_dir, &path, &bytes);
    }
    crate::native_files::write_private_atomic(&path, &bytes)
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
}

/// Thread-safe, revision-tracked preference store shared between the NSH panel
/// and the live viewer window/overlay so edits from either surface apply
/// immediately without echo loops and persist across restarts.
#[derive(Clone)]
pub struct ViewerPrefsStore {
    inner: Arc<Mutex<ViewerPrefsStoreInner>>,
    persistence: Arc<tokio::sync::Mutex<()>>,
    tx: watch::Sender<(u64, ViewerPrefs)>,
}

impl ViewerPrefsStore {
    pub fn open(data_dir: PathBuf) -> Self {
        let prefs = ViewerPrefs::load(&data_dir);
        let (tx, _) = watch::channel((0, prefs));
        Self {
            persistence: Arc::default(),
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
            persistence: Arc::default(),
            inner: Arc::new(Mutex::new(ViewerPrefsStoreInner {
                data_dir: None,
                rev: 0,
                prefs: initial,
            })),
            tx,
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
        let mut next = guard.prefs;
        mutate(&mut next);
        next = next.normalized();
        if next == guard.prefs {
            return Ok((guard.rev, guard.prefs));
        }
        if let Some(dir) = guard.data_dir.as_deref() {
            save_viewer_prefs(&next, dir)?;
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
}

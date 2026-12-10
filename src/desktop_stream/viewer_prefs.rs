//! Persisted desktop-stream viewer preferences and bidirectional sync store.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use tokio::sync::watch;

pub use miocube_types::desktop_stream::{
    AUDIO_VOLUME_STEPS, VIEWER_PREFS_FILE_NAME, ViewerPrefs, ViewerPrefsPatch,
    clamp_audio_volume_percent,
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
    use std::{
        io::Write,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        ptr::null_mut,
    };
    use windows_sys::Win32::{
        Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE},
        Security::{
            ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, AddAccessAllowedAce, GetTokenInformation,
            InitializeAcl, InitializeSecurityDescriptor, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES,
            SECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE, SetSecurityDescriptorControl,
            SetSecurityDescriptorDacl, SetSecurityDescriptorOwner, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        },
        Storage::FileSystem::{
            CREATE_NEW, CreateFileW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL,
            GetVolumeInformationByHandleW,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    // The token's default owner can be a group. Use the actual account SID
    // for both ownership and the sole ACE, without inheriting the directory ACL.
    let mut token = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    const TOKEN_USER_WORDS: usize =
        (size_of::<TOKEN_USER>() + SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<usize>());
    let mut user = [0usize; TOKEN_USER_WORDS];
    let mut returned = 0;
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            user.as_mut_ptr().cast(),
            size_of_val(&user) as u32,
            &mut returned,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let sid = unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    const ACL_WORDS: usize =
        (size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() + SECURITY_MAX_SID_SIZE as usize)
            .div_ceil(size_of::<u32>());
    let mut acl = [0u32; ACL_WORDS];
    let dacl = acl.as_mut_ptr().cast::<ACL>();
    let mut descriptor = SECURITY_DESCRIPTOR::default();
    let sd = (&raw mut descriptor).cast();
    // The SID, DACL and descriptor buffers live until CreateFileW returns.
    if unsafe {
        InitializeAcl(dacl, size_of_val(&acl) as u32, ACL_REVISION) == 0
            || AddAccessAllowedAce(dacl, ACL_REVISION, FILE_ALL_ACCESS, sid) == 0
            || InitializeSecurityDescriptor(sd, 1) == 0
            || SetSecurityDescriptorOwner(sd, sid, 0) == 0
            || SetSecurityDescriptorDacl(sd, 1, dacl, 0) == 0
            || SetSecurityDescriptorControl(sd, SE_DACL_PROTECTED, SE_DACL_PROTECTED) == 0
    } {
        return Err(io::Error::last_os_error());
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd,
        bInheritHandle: 0,
    };
    let temporary = dir.join(format!(".mio-{:032x}", rand::random::<u128>()));
    let name = crate::native_files::win32_wide_path(&temporary)?;
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut file = unsafe { fs::File::from_raw_handle(handle) };
    let result = (|| {
        const FILE_PERSISTENT_ACLS: u32 = 0x8;
        let mut flags = 0;
        if unsafe {
            GetVolumeInformationByHandleW(
                handle,
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                &mut flags,
                null_mut(),
                0,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if flags & FILE_PERSISTENT_ACLS == 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "viewer preferences volume does not enforce ACLs",
            ));
        }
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

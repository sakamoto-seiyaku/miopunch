//! Crash-safe host speaker auto-mute state machine and atomic restore store.
//!
//! Mirrors [`crate::DisplayRestoreStore`] so the host's original speaker mute
//! state is persisted atomically to `audio_mute_restore.json` BEFORE MioCube
//! mutes an endpoint, ensuring clean restoration on disconnect, toggle-off,
//! default-device switch, shutdown, or post-crash restart.
//!
//! Pure and cross-platform: unit-tested on Linux via [`MuteEndpointBackend`].

use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use serde::{Deserialize, Serialize};

/// File name of the crash-recovery record inside the application data directory.
pub const AUDIO_MUTE_RESTORE_FILE_NAME: &str = "audio_mute_restore.json";

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, thiserror::Error)]
pub enum AudioMuteError {
    #[error("音频播放端点 {0} 已不存在")]
    DeviceGone(String),
    #[error("没有可用的默认音频播放端点")]
    NoDefaultDevice,
    #[error("读取音频静音状态失败：{0}")]
    Query(String),
    #[error("设置音频静音状态失败：{0}")]
    Apply(String),
    #[error("音频静音还原记录读写失败：{0}")]
    Store(#[from] io::Error),
    #[error("音频静音还原记录已损坏：{0}")]
    Corrupt(#[from] serde_json::Error),
}

/// Persisted record tracking whether MioCube muted a specific render endpoint.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AudioMuteRestoreRecord {
    pub device_id: String,
    pub muted_by_miocube: bool,
}

/// Atomic JSON store for [`AudioMuteRestoreRecord`].
#[derive(Clone, Debug)]
pub struct AudioMuteRestoreStore {
    path: PathBuf,
}

impl AudioMuteRestoreStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn in_dir(dir: impl AsRef<Path>) -> Self {
        Self::new(dir.as_ref().join(AUDIO_MUTE_RESTORE_FILE_NAME))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<Option<AudioMuteRestoreRecord>, AudioMuteError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let record: AudioMuteRestoreRecord = serde_json::from_slice(&bytes)?;
        Ok(Some(record))
    }

    /// Writes `record` via temp file + `sync_all` + atomic replace so a crash
    /// never leaves a half-written restore file.
    pub fn save(&self, record: &AudioMuteRestoreRecord) -> Result<(), AudioMuteError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(record)?;
        let pid = std::process::id();
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut temp = self.path.clone().into_os_string();
        temp.push(format!(".tmp.{pid}.{seq}"));
        let temp = PathBuf::from(temp);
        let mut file = OpenOptions::new().write(true).create_new(true).open(&temp)?;
        let written = (|| -> io::Result<()> {
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            replace_file(&temp, &self.path)
        })();
        if let Err(error) = written {
            let _ = fs::remove_file(&temp);
            return Err(error.into());
        }
        Ok(())
    }

    pub fn clear(&self) -> Result<(), AudioMuteError> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

/// Platform seam for reading and mutating audio render endpoint mute state.
pub trait MuteEndpointBackend {
    /// Returns the ID of the current default audio render endpoint.
    fn default_render_device_id(&mut self) -> Result<String, AudioMuteError>;
    /// Queries whether `device_id` is currently muted.
    fn is_muted(&mut self, device_id: &str) -> Result<bool, AudioMuteError>;
    /// Sets the mute state of `device_id`.
    fn set_muted(&mut self, device_id: &str, muted: bool) -> Result<(), AudioMuteError>;
}

/// Outcome returned by [`HostAudioMuteController`] state transitions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MuteAction {
    /// Endpoint was originally unmuted; MioCube persisted the record and muted it.
    Muted { device_id: String },
    /// MioCube already holds the mute on this endpoint.
    AlreadyMutedByMiocube { device_id: String },
    /// Endpoint was already muted before MioCube acted; not owned by MioCube and
    /// will NOT be unmuted on restore.
    AlreadyMutedByHost { device_id: String },
    /// Restored `previous_device_id`, then muted the new default `device_id` and
    /// atomically updated the restore record.
    SwitchedAndMuted {
        previous_device_id: String,
        device_id: String,
    },
    /// Detected that the local user manually unmuted the endpoint mid-session;
    /// cleared the persisted record and disabled re-muting for this session.
    UserOverridden,
    /// Skipped muting because the local user manually unmuted during this session.
    SkippedUserOverridden,
}

/// Pure, crash-safe host auto-mute controller.
pub struct HostAudioMuteController<B: MuteEndpointBackend> {
    backend: B,
    store: AudioMuteRestoreStore,
    active_record: Option<AudioMuteRestoreRecord>,
    /// True when the endpoint no longer needs `set_muted(false)` (already
    /// restored, manually unmuted by the local user, device gone, or rolled
    /// back after a failed mute), but deleting the persisted restore record
    /// previously failed and must be retried without re-unmuting.
    cleanup_pending: bool,
    user_overridden: bool,
}

impl<B: MuteEndpointBackend> HostAudioMuteController<B> {
    pub fn new(backend: B, store: AudioMuteRestoreStore) -> Self {
        Self {
            backend,
            store,
            active_record: None,
            cleanup_pending: false,
            user_overridden: false,
        }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    pub fn store(&self) -> &AudioMuteRestoreStore {
        &self.store
    }

    /// Endpoint ID currently muted by MioCube in this session, if any.
    pub fn active_device_id(&self) -> Option<&str> {
        self.active_record
            .as_ref()
            .filter(|record| record.muted_by_miocube)
            .map(|record| record.device_id.as_str())
    }

    pub fn is_muted_by_miocube(&self) -> bool {
        self.active_device_id().is_some()
    }

    /// True after the local user manually unmuted mid-session.
    pub fn is_user_overridden(&self) -> bool {
        self.user_overridden
    }

    /// True when a previous `store.clear()` failed after the endpoint had
    /// already been released, so a subsequent `restore()` / `Drop` will retry
    /// deleting the file without calling `set_muted(false)` again.
    pub fn has_pending_cleanup(&self) -> bool {
        self.cleanup_pending
    }

    /// Post-crash startup recovery: restores an endpoint left muted by a prior
    /// run and clears the restore file. Never unmutes records where
    /// `muted_by_miocube` is `false`. Gone devices are cleared cleanly.
    pub fn recover(&mut self) -> Result<Option<AudioMuteRestoreRecord>, AudioMuteError> {
        if self.cleanup_pending {
            self.flush_pending_cleanup()?;
            return Ok(None);
        }
        let Some(record) = self.store.load()? else {
            return Ok(None);
        };
        if !record.muted_by_miocube {
            self.clear_store_or_mark_pending()?;
            return Ok(None);
        }
        match self.backend.set_muted(&record.device_id, false) {
            Ok(()) => {
                self.clear_store_or_mark_pending()?;
                Ok(Some(record))
            }
            Err(AudioMuteError::DeviceGone(_)) => {
                self.clear_store_or_mark_pending()?;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Engages auto-mute on the current default render endpoint.
    ///
    /// - If the local user already manually unmuted in this session, does nothing.
    /// - If the endpoint is already muted by the host, does NOT mark
    ///   `muted_by_miocube` and will NOT unmute on restore.
    /// - If the endpoint is unmuted, persists `{device_id, muted_by_miocube: true}`
    ///   atomically BEFORE muting.
    pub fn engage(&mut self) -> Result<MuteAction, AudioMuteError> {
        if self.user_overridden {
            return Ok(MuteAction::SkippedUserOverridden);
        }
        let device_id = self.backend.default_render_device_id()?;
        if let Some(active) = &self.active_record {
            if active.device_id == device_id {
                if !self.backend.is_muted(&device_id)? {
                    self.mark_user_overridden()?;
                    return Ok(MuteAction::UserOverridden);
                }
                return Ok(MuteAction::AlreadyMutedByMiocube { device_id });
            }
            return self.on_default_device_changed(&device_id);
        }
        self.flush_pending_cleanup()?;
        self.mute_new_device(&device_id, None)
    }

    /// Handles a Windows default render device switch mid-session:
    /// restores the previously muted endpoint FIRST, then mutes `new_device_id`
    /// (unless already muted by host) and updates the restore store atomically.
    pub fn on_default_device_changed(
        &mut self,
        new_device_id: &str,
    ) -> Result<MuteAction, AudioMuteError> {
        if self.user_overridden {
            return Ok(MuteAction::SkippedUserOverridden);
        }
        if let Some(active) = &self.active_record
            && active.device_id == new_device_id
        {
            if !self.backend.is_muted(new_device_id)? {
                self.mark_user_overridden()?;
                return Ok(MuteAction::UserOverridden);
            }
            return Ok(MuteAction::AlreadyMutedByMiocube {
                device_id: new_device_id.to_owned(),
            });
        }

        let previous_device_id = if let Some(old) = self.active_record.clone() {
            match self.backend.is_muted(&old.device_id) {
                Ok(false) => {
                    self.mark_user_overridden()?;
                    return Ok(MuteAction::UserOverridden);
                }
                Ok(true) => {
                    match self.backend.set_muted(&old.device_id, false) {
                        Ok(()) | Err(AudioMuteError::DeviceGone(_)) => {}
                        Err(error) => return Err(error),
                    }
                    self.active_record = None;
                    // Retire the old endpoint's persisted record BEFORE acquiring
                    // the next endpoint so a failure on the new endpoint cannot
                    // leave an orphaned record pointing at the old device.
                    self.clear_store_or_mark_pending()?;
                    Some(old.device_id)
                }
                Err(AudioMuteError::DeviceGone(_)) => {
                    self.active_record = None;
                    self.clear_store_or_mark_pending()?;
                    Some(old.device_id)
                }
                Err(error) => return Err(error),
            }
        } else {
            self.flush_pending_cleanup()?;
            None
        };

        self.mute_new_device(new_device_id, previous_device_id)
    }

    /// Queries the backend for the current default render endpoint and applies
    /// [`Self::on_default_device_changed`]. If no default endpoint exists,
    /// restores any previously muted device first.
    pub fn handle_default_device_change(&mut self) -> Result<MuteAction, AudioMuteError> {
        if self.user_overridden {
            return Ok(MuteAction::SkippedUserOverridden);
        }
        match self.backend.default_render_device_id() {
            Ok(device_id) => self.on_default_device_changed(&device_id),
            Err(AudioMuteError::NoDefaultDevice) => {
                let _ = self.restore();
                Err(AudioMuteError::NoDefaultDevice)
            }
            Err(error) => Err(error),
        }
    }

    /// Call when a WASAPI endpoint volume notification reports that `device_id`'s
    /// mute state changed. If the local user unmuted the MioCube-muted endpoint,
    /// marks the session as user-overridden, clears the persisted record, and
    /// stops re-muting for the remainder of the session.
    ///
    /// Returns `Ok(true)` when a user override was recorded.
    pub fn observe_endpoint_mute_changed(
        &mut self,
        device_id: &str,
        muted: bool,
    ) -> Result<bool, AudioMuteError> {
        if !muted
            && self
                .active_record
                .as_ref()
                .is_some_and(|record| record.muted_by_miocube && record.device_id == device_id)
        {
            self.mark_user_overridden()?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Polling fallback for detecting a local manual unmute mid-session when
    /// volume callbacks are unavailable.
    ///
    /// Returns `Ok(true)` when a user override was detected.
    pub fn poll_user_override(&mut self) -> Result<bool, AudioMuteError> {
        let Some(active) = self.active_record.as_ref() else {
            return Ok(false);
        };
        if !active.muted_by_miocube {
            return Ok(false);
        }
        match self.backend.is_muted(&active.device_id) {
            Ok(false) => {
                self.mark_user_overridden()?;
                Ok(true)
            }
            Ok(true) | Err(AudioMuteError::DeviceGone(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Restores the endpoint muted by MioCube in this session (e.g. on
    /// disconnect, toggle-off, or shutdown) and clears the persisted store.
    ///
    /// Returns `Ok(true)` if an endpoint was unmuted, `Ok(false)` if nothing
    /// needed restoring (already muted by host, user-overridden, or device gone).
    pub fn restore(&mut self) -> Result<bool, AudioMuteError> {
        let Some(record) = self.active_record.clone() else {
            // Even without an active in-memory record, retry any unresolved
            // crash/startup restore record still sitting on disk.
            if let Some(existing) = self.store.load()? {
                if existing.muted_by_miocube {
                    return Ok(self.recover()?.is_some());
                }
                self.clear_store_or_mark_pending()?;
            } else {
                self.flush_pending_cleanup()?;
            }
            return Ok(false);
        };
        if !record.muted_by_miocube {
            self.active_record = None;
            self.flush_pending_cleanup()?;
            return Ok(false);
        }
        match self.backend.set_muted(&record.device_id, false) {
            Ok(()) => {
                self.active_record = None;
                self.clear_store_or_mark_pending()?;
                Ok(true)
            }
            Err(AudioMuteError::DeviceGone(_)) => {
                self.active_record = None;
                self.clear_store_or_mark_pending()?;
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// Ends the current session cleanly: restores any MioCube-held mute and
    /// clears `user_overridden` so the next viewer session starts fresh.
    pub fn reset_session(&mut self) -> Result<(), AudioMuteError> {
        self.restore()?;
        self.user_overridden = false;
        Ok(())
    }

    fn mute_new_device(
        &mut self,
        device_id: &str,
        previous_device_id: Option<String>,
    ) -> Result<MuteAction, AudioMuteError> {
        // NEVER overwrite an unresolved restore record left on disk by an
        // earlier crash or failed startup recovery. Attempt recovery first; if
        // recovery fails, abort muting so the prior pre-mute snapshot stays
        // intact for a later recovery attempt.
        if let Some(existing) = self.store.load()? {
            if existing.muted_by_miocube {
                let _ = self.recover()?;
            } else {
                self.clear_store_or_mark_pending()?;
            }
        }
        let already_muted = self.backend.is_muted(device_id)?;
        if already_muted {
            return Ok(MuteAction::AlreadyMutedByHost {
                device_id: device_id.to_owned(),
            });
        }
        let record = AudioMuteRestoreRecord {
            device_id: device_id.to_owned(),
            muted_by_miocube: true,
        };
        // Persist BEFORE muting so a sudden crash can always restore.
        self.store.save(&record)?;
        if let Err(error) = self.backend.set_muted(device_id, true) {
            let _ = self.clear_store_or_mark_pending();
            return Err(error);
        }
        self.cleanup_pending = false;
        self.active_record = Some(record);
        match previous_device_id {
            Some(previous_device_id) => Ok(MuteAction::SwitchedAndMuted {
                previous_device_id,
                device_id: device_id.to_owned(),
            }),
            None => Ok(MuteAction::Muted {
                device_id: device_id.to_owned(),
            }),
        }
    }

    fn mark_user_overridden(&mut self) -> Result<(), AudioMuteError> {
        self.user_overridden = true;
        self.active_record = None;
        self.clear_store_or_mark_pending()
    }

    fn clear_store_or_mark_pending(&mut self) -> Result<(), AudioMuteError> {
        match self.store.clear() {
            Ok(()) => {
                self.cleanup_pending = false;
                Ok(())
            }
            Err(error) => {
                self.cleanup_pending = true;
                Err(error)
            }
        }
    }

    fn flush_pending_cleanup(&mut self) -> Result<(), AudioMuteError> {
        if self.cleanup_pending {
            self.clear_store_or_mark_pending()?;
        }
        Ok(())
    }
}

impl<B: MuteEndpointBackend> Drop for HostAudioMuteController<B> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// Atomically replaces `target` with `source`; on Windows uses write-through
/// `MoveFileExW` so the record survives a power loss right after publication.
#[cfg(windows)]
fn replace_file(source: &Path, target: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW},
        core::PCWSTR,
    };
    fn wide(path: &Path) -> io::Result<Vec<u16>> {
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        // Canonicalize the existing parent into extended-length form without
        // resolving the entry being replaced (which need not exist).
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .canonicalize()?;
        Ok(parent
            .join(name)
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect())
    }
    let (source, target) = (wide(source)?, wide(target)?);
    // SAFETY: both buffers are NUL-terminated and outlive the call.
    unsafe {
        MoveFileExW(
            PCWSTR(source.as_ptr()),
            PCWSTR(target.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|error| {
        let hr = error.code().0;
        // Preserve non-Win32 HRESULTs and unwrap HRESULT_FROM_WIN32.
        let code = if hr as u32 & 0xFFFF_0000 == 0x8007_0000 {
            hr & 0xFFFF
        } else {
            hr
        };
        io::Error::from_raw_os_error(code)
    })
}

#[cfg(not(windows))]
fn replace_file(source: &Path, target: &Path) -> io::Result<()> {
    fs::rename(source, target)?;
    if let Some(parent) = target.parent() {
        fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::RefCell,
        collections::BTreeMap,
        rc::Rc,
        sync::atomic::{AtomicU64, Ordering},
    };

    #[derive(Default)]
    struct MockState {
        default_device: Option<String>,
        endpoints: BTreeMap<String, bool>,
        fail_set_muted_for: Option<String>,
        fail_unmute_for: Option<String>,
        log: Vec<String>,
        verify_store_on_mute: Option<AudioMuteRestoreStore>,
        store_present_before_mute: bool,
    }

    #[derive(Clone, Default)]
    struct MockMuteBackend(Rc<RefCell<MockState>>);

    impl MockMuteBackend {
        fn with_endpoints(default: Option<&str>, endpoints: &[(&str, bool)]) -> Self {
            let mock = Self::default();
            {
                let mut state = mock.0.borrow_mut();
                state.default_device = default.map(str::to_owned);
                for (id, muted) in endpoints {
                    state.endpoints.insert((*id).to_owned(), *muted);
                }
            }
            mock
        }

        fn is_endpoint_muted(&self, id: &str) -> bool {
            self.0.borrow().endpoints[id]
        }

        fn set_default(&self, id: Option<&str>) {
            self.0.borrow_mut().default_device = id.map(str::to_owned);
        }

        fn remove_endpoint(&self, id: &str) {
            self.0.borrow_mut().endpoints.remove(id);
        }

        fn simulate_user_unmute(&self, id: &str) {
            let mut state = self.0.borrow_mut();
            state.endpoints.insert(id.to_owned(), false);
            state.log.push(format!("user_unmute {id}"));
        }

        fn log(&self) -> Vec<String> {
            self.0.borrow().log.clone()
        }
    }

    impl MuteEndpointBackend for MockMuteBackend {
        fn default_render_device_id(&mut self) -> Result<String, AudioMuteError> {
            self.0
                .borrow()
                .default_device
                .clone()
                .ok_or(AudioMuteError::NoDefaultDevice)
        }

        fn is_muted(&mut self, device_id: &str) -> Result<bool, AudioMuteError> {
            self.0
                .borrow()
                .endpoints
                .get(device_id)
                .copied()
                .ok_or_else(|| AudioMuteError::DeviceGone(device_id.to_owned()))
        }

        fn set_muted(&mut self, device_id: &str, muted: bool) -> Result<(), AudioMuteError> {
            let mut state = self.0.borrow_mut();
            if !state.endpoints.contains_key(device_id) {
                return Err(AudioMuteError::DeviceGone(device_id.to_owned()));
            }
            if muted
                && state
                    .fail_set_muted_for
                    .as_deref()
                    .is_some_and(|target| target == device_id)
            {
                return Err(AudioMuteError::Apply("injected mute error".into()));
            }
            if !muted
                && state
                    .fail_unmute_for
                    .as_deref()
                    .is_some_and(|target| target == device_id)
            {
                return Err(AudioMuteError::Apply("injected unmute error".into()));
            }
            if muted && let Some(store) = &state.verify_store_on_mute {
                state.store_present_before_mute = matches!(
                    store.load(),
                    Ok(Some(AudioMuteRestoreRecord {
                        device_id: ref saved_id,
                        muted_by_miocube: true,
                    })) if saved_id == device_id
                );
            }
            state.endpoints.insert(device_id.to_owned(), muted);
            state.log.push(format!(
                "{} {device_id}",
                if muted { "mute" } else { "unmute" }
            ));
            Ok(())
        }
    }

    fn temp_store(label: &str) -> AudioMuteRestoreStore {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "miocube-audio-mute-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        AudioMuteRestoreStore::in_dir(dir)
    }

    #[cfg(windows)]
    #[test]
    fn windows_long_path_replacement_reports_raw_sharing_violation() {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows::Win32::{
            Foundation::ERROR_SHARING_VIOLATION,
            Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE},
        };

        let base = temp_store("long-rename");
        let root = base.path().parent().unwrap();
        let directory = root.join("a".repeat(150)).join("b".repeat(150));
        fs::create_dir_all(&directory).unwrap();
        let target = directory.join("target");
        let source = directory.join("staging");
        fs::write(&source, b"new").unwrap();
        fs::write(&target, b"old").unwrap();
        let reader = OpenOptions::new()
            .read(true)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
            .open(&source)
            .unwrap();
        let error = replace_file(&source, &target).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(ERROR_SHARING_VIOLATION.0 as i32));
        assert_eq!(fs::read(&target).unwrap(), b"old");
        drop(reader);
        replace_file(&source, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn store_round_trips_atomically_and_handles_corrupt_and_clear() {
        let store = temp_store("roundtrip");
        assert_eq!(store.load().unwrap(), None);

        let record = AudioMuteRestoreRecord {
            device_id: "{0.0.0.00000000}.{speakers-1}".into(),
            muted_by_miocube: true,
        };
        store.save(&record).unwrap();
        assert_eq!(store.load().unwrap(), Some(record.clone()));

        let mut tmp_path = store.path().as_os_str().to_os_string();
        tmp_path.push(".tmp");
        assert!(!PathBuf::from(tmp_path).exists());

        store.clear().unwrap();
        store.clear().unwrap();
        assert_eq!(store.load().unwrap(), None);

        fs::write(store.path(), b"{corrupt").unwrap();
        assert!(matches!(store.load(), Err(AudioMuteError::Corrupt(_))));
        store.clear().unwrap();
    }

    #[test]
    fn case_a_already_muted_endpoint_is_not_owned_or_unmuted() {
        let mock = MockMuteBackend::with_endpoints(Some("spk-1"), &[("spk-1", true)]);
        let store = temp_store("already-muted");
        let mut ctrl = HostAudioMuteController::new(mock.clone(), store.clone());

        let action = ctrl.engage().unwrap();
        assert_eq!(
            action,
            MuteAction::AlreadyMutedByHost {
                device_id: "spk-1".into()
            }
        );
        assert!(!ctrl.is_muted_by_miocube());
        assert_eq!(ctrl.active_device_id(), None);
        assert_eq!(store.load().unwrap(), None);
        assert!(mock.log().is_empty());

        // Restore & drop must NOT unmute a host-muted endpoint.
        assert!(!ctrl.restore().unwrap());
        drop(ctrl);
        assert!(mock.is_endpoint_muted("spk-1"));
        assert!(mock.log().is_empty());
    }

    #[test]
    fn case_b_unmuted_endpoint_persists_before_mute_and_restores_on_disconnect_and_drop() {
        let mock = MockMuteBackend::with_endpoints(Some("spk-1"), &[("spk-1", false)]);
        let store = temp_store("unmuted-lifecycle");
        mock.0.borrow_mut().verify_store_on_mute = Some(store.clone());

        let mut ctrl = HostAudioMuteController::new(mock.clone(), store.clone());
        let action = ctrl.engage().unwrap();
        assert_eq!(
            action,
            MuteAction::Muted {
                device_id: "spk-1".into()
            }
        );
        assert!(mock.0.borrow().store_present_before_mute);
        assert!(mock.is_endpoint_muted("spk-1"));
        assert_eq!(ctrl.active_device_id(), Some("spk-1"));
        assert_eq!(
            store.load().unwrap(),
            Some(AudioMuteRestoreRecord {
                device_id: "spk-1".into(),
                muted_by_miocube: true,
            })
        );

        // Idempotent re-engage while already muted by us.
        assert_eq!(
            ctrl.engage().unwrap(),
            MuteAction::AlreadyMutedByMiocube {
                device_id: "spk-1".into()
            }
        );

        // Explicit restore (disconnect / toggle-off).
        assert!(ctrl.restore().unwrap());
        assert!(!mock.is_endpoint_muted("spk-1"));
        assert_eq!(store.load().unwrap(), None);
        assert_eq!(ctrl.active_device_id(), None);

        // Engage again and verify Drop restores on shutdown.
        assert_eq!(
            ctrl.engage().unwrap(),
            MuteAction::Muted {
                device_id: "spk-1".into()
            }
        );
        assert!(mock.is_endpoint_muted("spk-1"));
        drop(ctrl);
        assert!(!mock.is_endpoint_muted("spk-1"));
        assert_eq!(store.load().unwrap(), None);
    }

    #[test]
    fn case_b_post_crash_recovery_unmutes_persisted_endpoint_and_ignores_gone_or_unowned() {
        let store = temp_store("crash-recover");
        store
            .save(&AudioMuteRestoreRecord {
                device_id: "spk-crashed".into(),
                muted_by_miocube: true,
            })
            .unwrap();

        // Simulate fresh process startup after crash while spk-crashed is still muted.
        let mock = MockMuteBackend::with_endpoints(Some("spk-crashed"), &[("spk-crashed", true)]);
        let mut ctrl = HostAudioMuteController::new(mock.clone(), store.clone());
        let recovered = ctrl.recover().unwrap();
        assert_eq!(
            recovered,
            Some(AudioMuteRestoreRecord {
                device_id: "spk-crashed".into(),
                muted_by_miocube: true,
            })
        );
        assert!(!mock.is_endpoint_muted("spk-crashed"));
        assert_eq!(store.load().unwrap(), None);

        // Record with muted_by_miocube=false must NOT unmute.
        store
            .save(&AudioMuteRestoreRecord {
                device_id: "spk-host".into(),
                muted_by_miocube: false,
            })
            .unwrap();
        let mock2 = MockMuteBackend::with_endpoints(Some("spk-host"), &[("spk-host", true)]);
        let mut ctrl2 = HostAudioMuteController::new(mock2.clone(), store.clone());
        assert_eq!(ctrl2.recover().unwrap(), None);
        assert!(mock2.is_endpoint_muted("spk-host"));
        assert_eq!(store.load().unwrap(), None);

        // Unplugged device clears stale record cleanly.
        store
            .save(&AudioMuteRestoreRecord {
                device_id: "usb-gone".into(),
                muted_by_miocube: true,
            })
            .unwrap();
        let mock3 = MockMuteBackend::with_endpoints(Some("spk-1"), &[("spk-1", false)]);
        let mut ctrl3 = HostAudioMuteController::new(mock3.clone(), store.clone());
        assert_eq!(ctrl3.recover().unwrap(), None);
        assert_eq!(store.load().unwrap(), None);

        // Transient unmute failure keeps persisted record on disk for next retry.
        store
            .save(&AudioMuteRestoreRecord {
                device_id: "spk-1".into(),
                muted_by_miocube: true,
            })
            .unwrap();
        let mock4 = MockMuteBackend::with_endpoints(Some("spk-1"), &[("spk-1", true)]);
        mock4.0.borrow_mut().fail_unmute_for = Some("spk-1".into());
        let mut ctrl4 = HostAudioMuteController::new(mock4.clone(), store.clone());
        assert!(ctrl4.recover().is_err());
        assert!(store.load().unwrap().is_some());
    }

    #[test]
    fn case_c_default_device_switch_restores_old_first_then_mutes_new_atomically() {
        let mock = MockMuteBackend::with_endpoints(
            Some("spk-1"),
            &[("spk-1", false), ("headset-2", false), ("hdmi-muted", true)],
        );
        let store = temp_store("device-switch");
        let mut ctrl = HostAudioMuteController::new(mock.clone(), store.clone());

        assert_eq!(
            ctrl.engage().unwrap(),
            MuteAction::Muted {
                device_id: "spk-1".into()
            }
        );

        // Switch to unmuted headset-2: spk-1 MUST be unmuted BEFORE headset-2 is muted.
        mock.set_default(Some("headset-2"));
        let action = ctrl.handle_default_device_change().unwrap();
        assert_eq!(
            action,
            MuteAction::SwitchedAndMuted {
                previous_device_id: "spk-1".into(),
                device_id: "headset-2".into(),
            }
        );
        assert!(!mock.is_endpoint_muted("spk-1"));
        assert!(mock.is_endpoint_muted("headset-2"));
        assert_eq!(
            mock.log(),
            vec!["mute spk-1", "unmute spk-1", "mute headset-2"]
        );
        assert_eq!(
            store.load().unwrap(),
            Some(AudioMuteRestoreRecord {
                device_id: "headset-2".into(),
                muted_by_miocube: true,
            })
        );

        // Switch to already-muted hdmi-muted: restore headset-2, clear store, do NOT own hdmi-muted.
        mock.set_default(Some("hdmi-muted"));
        let action2 = ctrl.handle_default_device_change().unwrap();
        assert_eq!(
            action2,
            MuteAction::AlreadyMutedByHost {
                device_id: "hdmi-muted".into()
            }
        );
        assert!(!mock.is_endpoint_muted("headset-2"));
        assert!(mock.is_endpoint_muted("hdmi-muted"));
        assert_eq!(store.load().unwrap(), None);
        assert!(!ctrl.is_muted_by_miocube());

        // Restore must leave hdmi-muted muted.
        assert!(!ctrl.restore().unwrap());
        assert!(mock.is_endpoint_muted("hdmi-muted"));
    }

    #[test]
    fn case_c_device_switch_when_old_unplugged_still_mutes_new_and_updates_store() {
        let mock = MockMuteBackend::with_endpoints(
            Some("usb-1"),
            &[("usb-1", false), ("spk-2", false)],
        );
        let store = temp_store("switch-unplugged");
        let mut ctrl = HostAudioMuteController::new(mock.clone(), store.clone());
        ctrl.engage().unwrap();

        mock.remove_endpoint("usb-1");
        mock.set_default(Some("spk-2"));
        let action = ctrl.handle_default_device_change().unwrap();
        assert_eq!(
            action,
            MuteAction::SwitchedAndMuted {
                previous_device_id: "usb-1".into(),
                device_id: "spk-2".into(),
            }
        );
        assert!(mock.is_endpoint_muted("spk-2"));
        assert_eq!(
            store.load().unwrap(),
            Some(AudioMuteRestoreRecord {
                device_id: "spk-2".into(),
                muted_by_miocube: true,
            })
        );
    }

    #[test]
    fn case_d_local_manual_unmute_marks_user_overridden_clears_store_and_stops_remuting() {
        let mock = MockMuteBackend::with_endpoints(
            Some("spk-1"),
            &[("spk-1", false), ("headset-2", false)],
        );
        let store = temp_store("user-override");
        let mut ctrl = HostAudioMuteController::new(mock.clone(), store.clone());

        ctrl.engage().unwrap();
        assert!(ctrl.is_muted_by_miocube());
        assert!(store.load().unwrap().is_some());

        // Local user unmutes spk-1 in Windows volume tray (observed via callback).
        mock.simulate_user_unmute("spk-1");
        assert!(ctrl.observe_endpoint_mute_changed("spk-1", false).unwrap());
        assert!(ctrl.is_user_overridden());
        assert!(!ctrl.is_muted_by_miocube());
        assert_eq!(store.load().unwrap(), None);

        // Subsequent engage or default-device switch in the SAME session MUST NOT re-mute.
        assert_eq!(ctrl.engage().unwrap(), MuteAction::SkippedUserOverridden);
        assert!(!mock.is_endpoint_muted("spk-1"));

        mock.set_default(Some("headset-2"));
        assert_eq!(
            ctrl.handle_default_device_change().unwrap(),
            MuteAction::SkippedUserOverridden
        );
        assert!(!mock.is_endpoint_muted("headset-2"));
        assert_eq!(store.load().unwrap(), None);

        // Next session after reset_session() can engage auto-mute again.
        ctrl.reset_session().unwrap();
        assert!(!ctrl.is_user_overridden());
        assert_eq!(
            ctrl.engage().unwrap(),
            MuteAction::Muted {
                device_id: "headset-2".into()
            }
        );
        assert!(mock.is_endpoint_muted("headset-2"));
    }

    #[test]
    fn case_d_polling_detects_manual_unmute_mid_session() {
        let mock = MockMuteBackend::with_endpoints(Some("spk-1"), &[("spk-1", false)]);
        let store = temp_store("poll-override");
        let mut ctrl = HostAudioMuteController::new(mock.clone(), store.clone());

        ctrl.engage().unwrap();
        assert!(!ctrl.poll_user_override().unwrap());

        mock.simulate_user_unmute("spk-1");
        assert!(ctrl.poll_user_override().unwrap());
        assert!(ctrl.is_user_overridden());
        assert_eq!(store.load().unwrap(), None);
        assert_eq!(ctrl.engage().unwrap(), MuteAction::SkippedUserOverridden);
    }

    #[test]
    fn mute_failure_rolls_back_persisted_store() {
        let mock = MockMuteBackend::with_endpoints(Some("spk-1"), &[("spk-1", false)]);
        mock.0.borrow_mut().fail_set_muted_for = Some("spk-1".into());
        let store = temp_store("rollback");
        let mut ctrl = HostAudioMuteController::new(mock.clone(), store.clone());

        assert!(ctrl.engage().is_err());
        assert!(!ctrl.is_muted_by_miocube());
        assert_eq!(store.load().unwrap(), None);
    }

    #[test]
    fn save_uses_unique_temp_file_and_leaves_preexisting_tmp_untouched() {
        let store = temp_store("unique-tmp");
        let parent = store.path().parent().unwrap();
        fs::create_dir_all(parent).unwrap();
        let legacy_tmp = parent.join(format!("{AUDIO_MUTE_RESTORE_FILE_NAME}.tmp"));
        fs::write(&legacy_tmp, b"sentinel").unwrap();

        let rec = AudioMuteRestoreRecord {
            device_id: "spk-unique".into(),
            muted_by_miocube: true,
        };
        store.save(&rec).unwrap();
        assert_eq!(store.load().unwrap(), Some(rec));
        assert_eq!(fs::read(&legacy_tmp).unwrap(), b"sentinel");
    }

    #[test]
    fn device_switch_retires_old_record_before_acquiring_new_endpoint() {
        let mock = MockMuteBackend::with_endpoints(
            Some("spk-1"),
            &[("spk-1", false), ("headset-2", false)],
        );
        let store = temp_store("switch-retire-before-new");
        let mut ctrl = HostAudioMuteController::new(mock.clone(), store.clone());
        ctrl.engage().unwrap();
        assert_eq!(
            store.load().unwrap(),
            Some(AudioMuteRestoreRecord {
                device_id: "spk-1".into(),
                muted_by_miocube: true,
            })
        );

        // Fail when muting the new endpoint: old endpoint must already be unmuted
        // AND its restore record deleted (never left orphaned pointing to spk-1).
        mock.0.borrow_mut().fail_set_muted_for = Some("headset-2".into());
        mock.set_default(Some("headset-2"));
        assert!(ctrl.handle_default_device_change().is_err());
        assert!(!mock.is_endpoint_muted("spk-1"));
        assert!(!ctrl.is_muted_by_miocube());
        assert_eq!(store.load().unwrap(), None);

        // Also test when querying the new endpoint fails (device missing):
        mock.0.borrow_mut().fail_set_muted_for = None;
        mock.set_default(Some("spk-1"));
        ctrl.engage().unwrap();
        assert!(store.load().unwrap().is_some());
        assert!(ctrl.on_default_device_changed("nonexistent-3").is_err());
        assert!(!mock.is_endpoint_muted("spk-1"));
        assert_eq!(store.load().unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_pending_retries_delete_on_restore_and_drop_without_duplicate_unmute() {
        use std::os::unix::fs::PermissionsExt;

        // 1. After normal restore() where store.clear() fails: retry deletes file
        //    without issuing a second set_muted(false) call.
        {
            let mock = MockMuteBackend::with_endpoints(Some("spk-1"), &[("spk-1", false)]);
            let store = temp_store("cleanup-pending-restore");
            let parent = store.path().parent().unwrap().to_path_buf();
            let mut ctrl = HostAudioMuteController::new(mock.clone(), store.clone());
            ctrl.engage().unwrap();
            assert!(store.path().exists());

            // Make parent dir read-only so remove_file fails with PermissionDenied.
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
            let err = ctrl.restore();
            assert!(err.is_err());
            assert!(!mock.is_endpoint_muted("spk-1"));
            assert!(ctrl.has_pending_cleanup());
            assert_eq!(ctrl.active_device_id(), None);
            assert!(store.path().exists());

            let unmutes_after_first_restore = mock
                .log()
                .into_iter()
                .filter(|entry| entry == "unmute spk-1")
                .count();
            assert_eq!(unmutes_after_first_restore, 1);

            // Re-enable directory write permission and retry restore().
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(!ctrl.restore().unwrap());
            assert!(!ctrl.has_pending_cleanup());
            assert!(!store.path().exists());

            // Still exactly ONE set_muted(false) call!
            let unmutes_after_retry = mock
                .log()
                .into_iter()
                .filter(|entry| entry == "unmute spk-1")
                .count();
            assert_eq!(unmutes_after_retry, 1);
        }

        // 2. After local manual unmute where store.clear() fails: Drop retries
        //    deleting the file without EVER calling set_muted(false).
        {
            let mock = MockMuteBackend::with_endpoints(Some("spk-1"), &[("spk-1", false)]);
            let store = temp_store("cleanup-pending-manual-drop");
            let parent = store.path().parent().unwrap().to_path_buf();
            {
                let mut ctrl = HostAudioMuteController::new(mock.clone(), store.clone());
                ctrl.engage().unwrap();
                mock.simulate_user_unmute("spk-1");

                fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
                assert!(ctrl.observe_endpoint_mute_changed("spk-1", false).is_err());
                assert!(ctrl.is_user_overridden());
                assert!(ctrl.has_pending_cleanup());
                assert!(store.path().exists());

                // Restore directory permissions before Drop fires.
                fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
            }
            assert!(!store.path().exists());
            let unmute_calls = mock
                .log()
                .into_iter()
                .filter(|entry| entry.starts_with("unmute "))
                .count();
            assert_eq!(unmute_calls, 0);
        }

        // 3. Startup recover() where store.clear() fails routes through
        //    cleanup_pending so a subsequent recover()/restore()/Drop only
        //    deletes the file and NEVER re-unmutes an endpoint the user later
        //    deliberately muted.
        {
            let mut mock = MockMuteBackend::with_endpoints(Some("spk-1"), &[("spk-1", true)]);
            let store = temp_store("cleanup-pending-recover");
            let parent = store.path().parent().unwrap().to_path_buf();
            store
                .save(&AudioMuteRestoreRecord {
                    device_id: "spk-1".to_owned(),
                    muted_by_miocube: true,
                })
                .unwrap();

            let mut ctrl = HostAudioMuteController::new(mock.clone(), store.clone());
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
            assert!(ctrl.recover().is_err());
            assert!(ctrl.has_pending_cleanup());
            assert!(!mock.is_muted("spk-1").unwrap());
            assert!(store.path().exists());

            // User deliberately re-mutes spk-1 before retry.
            mock.set_muted("spk-1", true).unwrap();
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();

            // Subsequent recover() only finishes file deletion; leaves user's mute intact.
            assert!(ctrl.recover().unwrap().is_none());
            assert!(!ctrl.has_pending_cleanup());
            assert!(!store.path().exists());
            assert!(mock.is_muted("spk-1").unwrap());
            let unmute_calls = mock
                .log()
                .into_iter()
                .filter(|entry| entry == "unmute spk-1")
                .count();
            assert_eq!(unmute_calls, 1);
        }
    }

    #[test]
    fn engage_recovers_unresolved_record_and_never_overwrites_on_recovery_failure() {
        // Case 1: Unresolved prior crash record for old-spk where recovery fails
        // must NOT be overwritten when engaging on new-spk.
        let mock_fail = MockMuteBackend::with_endpoints(
            Some("new-spk"),
            &[("old-spk", true), ("new-spk", false)],
        );
        mock_fail.0.borrow_mut().fail_unmute_for = Some("old-spk".to_owned());
        let store_fail = temp_store("unresolved-record-fail");
        let stale_record = AudioMuteRestoreRecord {
            device_id: "old-spk".to_owned(),
            muted_by_miocube: true,
        };
        store_fail.save(&stale_record).unwrap();

        let mut ctrl_fail = HostAudioMuteController::new(mock_fail.clone(), store_fail.clone());
        assert!(ctrl_fail.engage().is_err());
        assert!(!ctrl_fail.is_muted_by_miocube());
        // The unresolved prior record must remain intact on disk, and new-spk must stay unmuted.
        assert_eq!(store_fail.load().unwrap(), Some(stale_record));
        assert!(!mock_fail.is_endpoint_muted("new-spk"));
        assert!(mock_fail.is_endpoint_muted("old-spk"));

        // Case 2: Once old-spk recovers cleanly, engage() restores old-spk first,
        // clears the stale record, then mutes new-spk and records new-spk.
        mock_fail.0.borrow_mut().fail_unmute_for = None;
        let action = ctrl_fail.engage().unwrap();
        assert_eq!(
            action,
            MuteAction::Muted {
                device_id: "new-spk".to_owned()
            }
        );
        assert!(!mock_fail.is_endpoint_muted("old-spk"));
        assert!(mock_fail.is_endpoint_muted("new-spk"));
        assert_eq!(
            store_fail.load().unwrap(),
            Some(AudioMuteRestoreRecord {
                device_id: "new-spk".to_owned(),
                muted_by_miocube: true,
            })
        );
        ctrl_fail.restore().unwrap();
    }

    #[test]
    fn user_override_persists_across_restore_and_reengage_until_reset_session() {
        let mock = MockMuteBackend::with_endpoints(Some("spk-1"), &[("spk-1", false)]);
        let store = temp_store("user-override-persists");
        let mut ctrl = HostAudioMuteController::new(mock.clone(), store);

        assert_eq!(
            ctrl.engage().unwrap(),
            MuteAction::Muted {
                device_id: "spk-1".to_owned()
            }
        );
        // Local user manually unmutes mid-session.
        mock.simulate_user_unmute("spk-1");
        assert!(ctrl.poll_user_override().unwrap());
        assert!(ctrl.is_user_overridden());

        // Host toggles auto-mute OFF (`restore()`) then ON (`engage()`) mid-session
        // WITHOUT ending the viewer session: manual override MUST stay latched!
        assert!(!ctrl.restore().unwrap());
        assert!(ctrl.is_user_overridden());
        assert_eq!(ctrl.engage().unwrap(), MuteAction::SkippedUserOverridden);
        assert!(!mock.is_endpoint_muted("spk-1"));

        // Only a new viewer session (`reset_session()`) clears user_overridden.
        ctrl.reset_session().unwrap();
        assert!(!ctrl.is_user_overridden());
        assert_eq!(
            ctrl.engage().unwrap(),
            MuteAction::Muted {
                device_id: "spk-1".to_owned()
            }
        );
        ctrl.restore().unwrap();
    }
}

//! Host display-mode control for the desktop stream `主机分辨率 = 跟随观看端`.
//!
//! The pure selection and persistence logic is cross-platform (and unit-tested
//! on Linux); only [`GdiDisplayModeBackend`] touches `ChangeDisplaySettingsExW`.
//!
//! Safety contract: the original mode of a display is persisted atomically to a
//! restore file BEFORE the mode is changed, so [`DisplayModeController::recover`]
//! can undo it after a crash, and [`DisplayModeController::restore`] runs before
//! switching to another display, on session end and on shutdown.

use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use serde::{Deserialize, Serialize};

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// File name of the crash-recovery record inside the application data directory.
pub const DISPLAY_RESTORE_FILE_NAME: &str = "desktop-stream-display-restore.json";
const RESTORE_FILE_VERSION: u32 = 1;

#[derive(Debug, thiserror::Error)]
pub enum DisplayModeError {
    #[error("显示器 {0} 已不存在")]
    DeviceGone(String),
    #[error("读取显示模式失败：{0}")]
    Query(String),
    #[error("切换显示模式失败：{0}")]
    Apply(String),
    #[error("显示模式还原记录读写失败：{0}")]
    Store(#[from] io::Error),
    #[error("显示模式还原记录已损坏：{0}")]
    Corrupt(#[from] serde_json::Error),
}

/// A physical display mode (never rotated).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

impl DisplayMode {
    pub fn area(self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

/// Everything needed to put one display back exactly as it was.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayModeRecord {
    pub device_name: String,
    pub mode: DisplayMode,
    pub bits_per_pel: u32,
    pub position_x: i32,
    pub position_y: i32,
}

#[derive(Debug, Serialize, Deserialize)]
struct RestoreFile {
    version: u32,
    // Only unfinished restores. An empty list is a durable cleanup-only journal.
    records: Vec<DisplayModeRecord>,
}

/// Result of choosing a host mode for a viewer's physical monitor size.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModeChoice {
    /// The current mode already is the closest mode not larger than the viewer.
    AlreadyMatches,
    /// Change to this supported mode.
    Change(DisplayMode),
    /// No supported mode fits inside the viewer's monitor.
    NoMatch,
}

/// Picks the largest supported mode that fits within `client` (both axes),
/// breaking ties by the refresh rate closest to the current one (preferring a
/// higher rate on equal distance).
pub fn select_closest_mode(
    supported: &[DisplayMode],
    current: DisplayMode,
    client: (u32, u32),
) -> ModeChoice {
    let best = supported
        .iter()
        .copied()
        .filter(|mode| mode.width > 0 && mode.height > 0)
        .filter(|mode| mode.width <= client.0 && mode.height <= client.1)
        .max_by_key(|mode| {
            let distance = mode.refresh_hz.abs_diff(current.refresh_hz);
            (mode.area(), std::cmp::Reverse(distance), mode.refresh_hz)
        });
    match best {
        None => ModeChoice::NoMatch,
        Some(mode) if mode.width == current.width && mode.height == current.height => {
            ModeChoice::AlreadyMatches
        }
        Some(mode) => ModeChoice::Change(mode),
    }
}

/// Stable display id: the trailing number of `\\.\DISPLAYn`; falls back to a
/// deterministic FNV-1a hash (high bit set) for unusual device names.
pub fn display_id_from_device_name(device_name: &str) -> u32 {
    let digits: String = device_name
        .chars()
        .rev()
        .take_while(char::is_ascii_digit)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if let Ok(id) = digits.parse::<u32>()
        && id < 0x8000_0000
    {
        return id;
    }
    let mut hash = 0x811c_9dc5_u32;
    for byte in device_name.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash | 0x8000_0000
}

/// Atomic JSON store for [`DisplayModeRecord`]s.
#[derive(Clone, Debug)]
pub struct DisplayRestoreStore {
    path: PathBuf,
    #[cfg(test)]
    fail_save: bool,
    #[cfg(test)]
    fail_clear: bool,
}

impl DisplayRestoreStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            #[cfg(test)]
            fail_save: false,
            #[cfg(test)]
            fail_clear: false,
        }
    }

    pub fn in_dir(dir: impl AsRef<Path>) -> Self {
        Self::new(dir.as_ref().join(DISPLAY_RESTORE_FILE_NAME))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<Vec<DisplayModeRecord>, DisplayModeError> {
        Ok(self.load_file()?.map_or_else(Vec::new, |file| file.records))
    }

    fn load_file(&self) -> Result<Option<RestoreFile>, DisplayModeError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    /// Writes `records` via temp file + fsync + rename so a crash never leaves
    /// a truncated record.
    pub fn save(&self, records: &[DisplayModeRecord]) -> Result<(), DisplayModeError> {
        #[cfg(test)]
        if self.fail_save {
            return Err(io::Error::other("forced journal write failure").into());
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(&RestoreFile {
            version: RESTORE_FILE_VERSION,
            records: records.to_vec(),
        })?;
        let mut temp = self.path.clone().into_os_string();
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        temp.push(format!(".tmp.{}.{seq}", std::process::id()));
        let temp = PathBuf::from(temp);
        let written = (|| -> io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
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

    pub fn clear(&self) -> Result<(), DisplayModeError> {
        #[cfg(test)]
        if self.fail_clear {
            return Err(io::Error::other("forced journal removal failure").into());
        }
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

/// Platform seam for reading and changing display modes.
pub trait DisplayModeBackend {
    fn current(&mut self, device_name: &str) -> Result<DisplayModeRecord, DisplayModeError>;
    fn supported(&mut self, device_name: &str) -> Result<Vec<DisplayMode>, DisplayModeError>;
    /// Changes only resolution/refresh; keeps depth and desktop position.
    fn apply(&mut self, device_name: &str, mode: DisplayMode) -> Result<(), DisplayModeError>;
    /// Puts a display back exactly as recorded.
    fn restore(&mut self, record: &DisplayModeRecord) -> Result<(), DisplayModeError>;
}

/// Outcome of a `跟随观看端` request.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModeOutcome {
    /// Whether the host display mode (resolution) changed during this call.
    pub changed: bool,
    /// Clear viewer-facing status text when the request was not satisfied exactly.
    pub notice: Option<String>,
}

/// One controller per interactive desktop agent and restore journal. Serialize
/// desktop-ready recovery ticks and capture requests through this same owner.
pub struct DisplayModeController<B: DisplayModeBackend> {
    backend: B,
    store: DisplayRestoreStore,
    saved: Vec<DisplayModeRecord>,
    journal: Journal,
    session: SessionMode,
}

// Never reload an old file after physical success but failed publication.
// The in-memory list now contains exactly the outstanding physical work.
enum Journal {
    Unloaded,
    Clean,
    WritePending,
    CleanupPending,
}

enum SessionMode {
    Idle,
    Following(String),
    // A failed switch must still block changes to another display, but
    // desktop-ready ticks can now retry the released display too.
    Releasing(String),
}

impl<B: DisplayModeBackend> DisplayModeController<B> {
    pub fn new(backend: B, store: DisplayRestoreStore) -> Self {
        Self {
            backend,
            store,
            saved: Vec::new(),
            journal: Journal::Unloaded,
            session: SessionMode::Idle,
        }
    }

    /// The session's adopted display, until it has physically retired.
    pub fn changed_device(&self) -> Option<&str> {
        match &self.session {
            SessionMode::Idle => None,
            SessionMode::Following(name) | SessionMode::Releasing(name) => Some(name),
        }
    }

    /// True before the first desktop-ready check, after a failed recovery,
    /// or while journal work remains. A live client mode alone needs no tick.
    pub fn has_pending_recovery(&self) -> bool {
        !matches!(self.journal, Journal::Clean)
            || self.saved.iter().any(|record| !self.following(record))
    }

    fn following(&self, record: &DisplayModeRecord) -> bool {
        matches!(&self.session, SessionMode::Following(name) if name == &record.device_name)
    }

    fn sync_journal(&mut self) -> Result<(), DisplayModeError> {
        if matches!(self.journal, Journal::Unloaded) {
            self.journal = match self.store.load_file()? {
                None => Journal::Clean,
                Some(file) if file.records.is_empty() => Journal::CleanupPending,
                Some(file) => {
                    self.saved = file.records;
                    Journal::Clean
                }
            };
        }
        if matches!(self.journal, Journal::WritePending) {
            self.store.save(&self.saved)?;
            self.journal = if self.saved.is_empty() {
                Journal::CleanupPending
            } else {
                Journal::Clean
            };
        }
        if matches!(self.journal, Journal::CleanupPending) {
            self.store.clear()?;
            self.journal = Journal::Clean;
        }
        Ok(())
    }

    /// Run at startup and again when the desktop is available and recovery
    /// remains pending. Never undo an active client mode. Retire each success
    /// or missing device before proceeding, even if a neighbour failed.
    pub fn recover(&mut self) -> Result<Vec<DisplayModeRecord>, DisplayModeError> {
        self.sync_journal()?;
        let mut restored = Vec::new();
        let mut first_error = None;
        for index in (0..self.saved.len()).rev() {
            let record = &self.saved[index];
            if self.following(record) {
                continue;
            }
            let success = match self.backend.restore(record) {
                Ok(()) => true,
                Err(DisplayModeError::DeviceGone(_)) => false,
                Err(error) => {
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            let record = self.saved.remove(index);
            if self.changed_device() == Some(record.device_name.as_str()) {
                self.session = SessionMode::Idle;
            }
            if success {
                restored.push(record);
            }
            self.journal = Journal::WritePending;
            self.sync_journal()?;
        }
        first_error.map_or(Ok(restored), Err)
    }

    /// Applies the closest host mode that fits the viewer's physical monitor.
    /// Any previously changed other display is restored FIRST.
    pub fn apply_client_size(&mut self, device_name: &str, client: (u32, u32)) -> ModeOutcome {
        self.apply_target_size(device_name, client, "匹配本机")
    }

    /// Applies the closest host mode that fits `target` (adapting landscape
    /// targets for portrait displays). Any previously changed other display is
    /// restored FIRST, and the original mode of `device_name` is preserved across
    /// consecutive target switches until `restore()`.
    pub fn apply_target_size(
        &mut self,
        device_name: &str,
        target: (u32, u32),
        reason_label: &str,
    ) -> ModeOutcome {
        if let Err(error) = self.sync_journal() {
            if matches!(self.journal, Journal::Unloaded) {
                return ModeOutcome {
                    changed: false,
                    notice: Some(format!("无法读取显示模式还原记录，保持主机分辨率：{error}")),
                };
            }
            return retirement_notice(error);
        }
        if self
            .changed_device()
            .is_some_and(|device| device != device_name)
            && let Err(error) = self.restore()
        {
            return ModeOutcome {
                changed: false,
                notice: Some(format!(
                    "无法还原上一块显示器的分辨率，保持主机分辨率：{error}"
                )),
            };
        }
        let current = match self.backend.current(device_name) {
            Ok(record) => record,
            Err(error) => return failed_notice(error, reason_label),
        };
        let supported = match self.backend.supported(device_name) {
            Ok(modes) => modes,
            Err(error) => return failed_notice(error, reason_label),
        };
        let saved_original = self
            .saved
            .iter()
            .find(|record| record.device_name == current.device_name)
            .cloned();
        let recorded = saved_original.is_some();
        let oriented = orient_target_for_mode(current.mode, target);
        let reference_mode = DisplayMode {
            width: current.mode.width,
            height: current.mode.height,
            refresh_hz: saved_original
                .as_ref()
                .map_or(current.mode.refresh_hz, |record| record.mode.refresh_hz),
        };
        match select_closest_mode(&supported, reference_mode, oriented) {
            ModeChoice::AlreadyMatches => {
                // A failed startup restore may already match the requested size.
                // Adopt the original without letting a later tick undo this request.
                if recorded {
                    self.session = SessionMode::Following(current.device_name);
                }
                ModeOutcome::default()
            }
            ModeChoice::NoMatch => {
                let undone = recorded;
                if undone && let Err(error) = self.restore() {
                    return ModeOutcome {
                        changed: !self.saved.iter().any(|r| r.device_name == device_name),
                        notice: Some(format!("没有匹配的分辨率，主机分辨率还原未完成：{error}")),
                    };
                }
                // Report the mode the display actually has after the undo.
                let shown = if undone {
                    self.backend
                        .current(device_name)
                        .map_or(current.mode, |record| record.mode)
                } else {
                    current.mode
                };
                let notice = if is_client_match_label(reason_label) {
                    format!(
                        "主机不支持 {}×{}，已保持主机分辨率 {}×{}",
                        oriented.0, oriented.1, shown.width, shown.height
                    )
                } else {
                    format!(
                        "主机不支持 {}×{}（{}），已保持主机分辨率 {}×{} 并降级为编码缩放",
                        oriented.0, oriented.1, reason_label, shown.width, shown.height
                    )
                };
                ModeOutcome {
                    changed: undone,
                    notice: Some(notice),
                }
            }
            ModeChoice::Change(mode) => {
                if let Some(original) = saved_original.as_ref()
                    && mode == original.mode
                {
                    return match self.restore() {
                        Ok(()) => ModeOutcome {
                            changed: true,
                            notice: Some(format!(
                                "主机分辨率已还原为原始 {}×{} @{}Hz",
                                original.mode.width,
                                original.mode.height,
                                original.mode.refresh_hz
                            )),
                        },
                        Err(error) => ModeOutcome {
                            changed: !self.saved.iter().any(|r| r.device_name == device_name),
                            notice: Some(format!("主机分辨率还原未完成：{error}")),
                        },
                    };
                }
                if !recorded {
                    // Persist the original BEFORE touching the display.
                    self.saved.push(current);
                    if let Err(error) = self.store.save(&self.saved) {
                        self.saved.pop();
                        return ModeOutcome {
                            changed: false,
                            notice: Some(format!(
                                "无法写入显示模式还原记录，保持主机分辨率：{error}"
                            )),
                        };
                    }
                }
                match self.backend.apply(device_name, mode) {
                    Ok(()) => {
                        self.session = SessionMode::Following(device_name.to_owned());
                        let notice = if reason_label.is_empty() {
                            format!(
                                "主机分辨率已切换为 {}×{} @{}Hz",
                                mode.width, mode.height, mode.refresh_hz
                            )
                        } else {
                            format!(
                                "主机分辨率已切换为 {}×{} @{}Hz（{} {}×{}）",
                                mode.width,
                                mode.height,
                                mode.refresh_hz,
                                reason_label,
                                oriented.0,
                                oriented.1
                            )
                        };
                        ModeOutcome {
                            changed: true,
                            notice: Some(notice),
                        }
                    }
                    Err(error) => {
                        if !recorded {
                            self.saved.pop();
                            self.journal = Journal::WritePending;
                            if let Err(rollback) = self.sync_journal() {
                                return ModeOutcome {
                                    changed: false,
                                    notice: Some(format!(
                                        "无法切换主机分辨率：{error}；还原记录回滚失败：{rollback}"
                                    )),
                                };
                            }
                        }
                        failed_notice(error, reason_label)
                    }
                }
            }
        }
    }

    /// KeepHost and session end release the active display and also retry
    /// any startup work. A failed release remains eligible for idle recovery.
    pub fn restore(&mut self) -> Result<(), DisplayModeError> {
        if let SessionMode::Following(name) = &self.session {
            // An adopted crash record need not be last in the journal. Undo
            // the active mode first, before an unrelated retirement can fail.
            if let Some(index) = self.saved.iter().position(|r| r.device_name == *name) {
                let active = self.saved.remove(index);
                self.saved.push(active);
            }
            self.session = SessionMode::Releasing(name.clone());
        }
        self.recover().map(|_| ())
    }
}

impl<B: DisplayModeBackend> Drop for DisplayModeController<B> {
    fn drop(&mut self) {
        if self.changed_device().is_some() {
            let _ = self.restore();
        } else if matches!(
            self.journal,
            Journal::WritePending | Journal::CleanupPending
        ) {
            let _ = self.sync_journal();
        }
    }
}

fn orient_target_for_mode(current: DisplayMode, target: (u32, u32)) -> (u32, u32) {
    if current.height > current.width && target.0 > target.1 {
        (target.1, target.0)
    } else {
        target
    }
}

fn is_client_match_label(reason_label: &str) -> bool {
    reason_label.is_empty() || reason_label == "匹配本机" || reason_label == "观看端"
}

fn failed_notice(error: DisplayModeError, reason_label: &str) -> ModeOutcome {
    let notice = if is_client_match_label(reason_label) {
        format!("无法切换主机分辨率，保持主机分辨率：{error}")
    } else {
        format!("无法切换主机分辨率（{error}），已保持主机分辨率并降级为编码缩放")
    };
    ModeOutcome {
        changed: false,
        notice: Some(notice),
    }
}

fn retirement_notice(error: DisplayModeError) -> ModeOutcome {
    ModeOutcome {
        changed: false,
        notice: Some(format!(
            "上次显示模式还原记录尚未清理，保持主机分辨率：{error}"
        )),
    }
}

#[cfg(windows)]
pub use gdi::{GdiDisplayModeBackend, current_display_mode};

#[cfg(windows)]
mod gdi {
    use super::{DisplayMode, DisplayModeBackend, DisplayModeError, DisplayModeRecord};
    use windows::{
        Win32::Graphics::Gdi::{
            CDS_TEST, CDS_TYPE, ChangeDisplaySettingsExW, DEVMODEW, DISP_CHANGE_SUCCESSFUL,
            DM_BITSPERPEL, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, DM_POSITION,
            DMDO_DEFAULT, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_MODE, EnumDisplaySettingsW,
        },
        core::PCWSTR,
    };

    fn wide(name: &str) -> Vec<u16> {
        name.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn query(device: &[u16], index: ENUM_DISPLAY_SETTINGS_MODE) -> Option<DEVMODEW> {
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: `device` is NUL-terminated and `mode` is a sized DEVMODEW.
        unsafe { EnumDisplaySettingsW(PCWSTR(device.as_ptr()), index, &mut mode) }
            .as_bool()
            .then_some(mode)
    }

    fn record_of(device_name: &str, mode: &DEVMODEW) -> DisplayModeRecord {
        // SAFETY: the display-oriented arm of the union is valid for display devices.
        let position = unsafe { mode.Anonymous1.Anonymous2.dmPosition };
        DisplayModeRecord {
            device_name: device_name.to_owned(),
            mode: DisplayMode {
                width: mode.dmPelsWidth,
                height: mode.dmPelsHeight,
                refresh_hz: mode.dmDisplayFrequency,
            },
            bits_per_pel: mode.dmBitsPerPel,
            position_x: position.x,
            position_y: position.y,
        }
    }

    /// Current physical mode of `device_name` (`\\.\DISPLAYn`), if it still exists.
    pub fn current_display_mode(device_name: &str) -> Option<DisplayModeRecord> {
        let device = wide(device_name);
        query(&device, ENUM_CURRENT_SETTINGS).map(|mode| record_of(device_name, &mode))
    }

    fn change(device: &[u16], mode: &DEVMODEW, flags: CDS_TYPE) -> Result<(), DisplayModeError> {
        // SAFETY: `device` is NUL-terminated and `mode` outlives the call.
        let result = unsafe {
            ChangeDisplaySettingsExW(PCWSTR(device.as_ptr()), Some(mode), None, flags, None)
        };
        if result == DISP_CHANGE_SUCCESSFUL {
            Ok(())
        } else {
            Err(DisplayModeError::Apply(format!(
                "ChangeDisplaySettingsExW 返回 {}",
                result.0
            )))
        }
    }

    /// `ChangeDisplaySettingsExW` backend. Changes are dynamic and are NOT saved
    /// to the registry, so a reboot also returns the display to its saved mode.
    #[derive(Debug, Default)]
    pub struct GdiDisplayModeBackend;

    impl DisplayModeBackend for GdiDisplayModeBackend {
        fn current(&mut self, device_name: &str) -> Result<DisplayModeRecord, DisplayModeError> {
            current_display_mode(device_name)
                .ok_or_else(|| DisplayModeError::DeviceGone(device_name.to_owned()))
        }

        fn supported(&mut self, device_name: &str) -> Result<Vec<DisplayMode>, DisplayModeError> {
            let device = wide(device_name);
            let current = query(&device, ENUM_CURRENT_SETTINGS)
                .ok_or_else(|| DisplayModeError::DeviceGone(device_name.to_owned()))?;
            let mut modes = Vec::new();
            for index in 0.. {
                let Some(mode) = query(&device, ENUM_DISPLAY_SETTINGS_MODE(index)) else {
                    break;
                };
                // SAFETY: display-oriented union arm.
                let orientation = unsafe { mode.Anonymous1.Anonymous2.dmDisplayOrientation };
                if mode.dmBitsPerPel != current.dmBitsPerPel || orientation != DMDO_DEFAULT {
                    continue;
                }
                let mode = DisplayMode {
                    width: mode.dmPelsWidth,
                    height: mode.dmPelsHeight,
                    refresh_hz: mode.dmDisplayFrequency,
                };
                if !modes.contains(&mode) {
                    modes.push(mode);
                }
            }
            Ok(modes)
        }

        fn apply(&mut self, device_name: &str, mode: DisplayMode) -> Result<(), DisplayModeError> {
            let device = wide(device_name);
            let mut devmode = query(&device, ENUM_CURRENT_SETTINGS)
                .ok_or_else(|| DisplayModeError::DeviceGone(device_name.to_owned()))?;
            devmode.dmPelsWidth = mode.width;
            devmode.dmPelsHeight = mode.height;
            devmode.dmDisplayFrequency = mode.refresh_hz;
            // No DM_POSITION: Windows keeps the monitor adjacent to its
            // neighbours instead of leaving a gap/overlap at the old origin.
            devmode.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            devmode.dmDriverExtra = 0;
            devmode.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY | DM_BITSPERPEL;
            change(&device, &devmode, CDS_TEST)?;
            change(&device, &devmode, CDS_TYPE(0))
        }

        fn restore(&mut self, record: &DisplayModeRecord) -> Result<(), DisplayModeError> {
            let device = wide(&record.device_name);
            let mut devmode = query(&device, ENUM_CURRENT_SETTINGS)
                .ok_or_else(|| DisplayModeError::DeviceGone(record.device_name.clone()))?;
            devmode.dmPelsWidth = record.mode.width;
            devmode.dmPelsHeight = record.mode.height;
            devmode.dmDisplayFrequency = record.mode.refresh_hz;
            devmode.dmBitsPerPel = record.bits_per_pel;
            devmode.Anonymous1.Anonymous2.dmPosition.x = record.position_x;
            devmode.Anonymous1.Anonymous2.dmPosition.y = record.position_y;
            devmode.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            devmode.dmDriverExtra = 0;
            devmode.dmFields =
                DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY | DM_BITSPERPEL | DM_POSITION;
            change(&device, &devmode, CDS_TYPE(0))
        }
    }
}

/// Atomically replaces `target` with `source`; on Windows uses write-through
/// `MoveFileExW` so the record survives a power loss right after publication.
#[cfg(windows)]
fn replace_file(source: &Path, target: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        },
        core::PCWSTR,
    };
    let wide = |path: &Path| -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };
    let (source, target) = (wide(source), wide(target));
    // SAFETY: both buffers are NUL-terminated and outlive the call.
    unsafe {
        MoveFileExW(
            PCWSTR(source.as_ptr()),
            PCWSTR(target.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(io::Error::from)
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
    use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

    fn mode(width: u32, height: u32, refresh_hz: u32) -> DisplayMode {
        DisplayMode {
            width,
            height,
            refresh_hz,
        }
    }

    #[derive(Default)]
    struct FakeState {
        current: BTreeMap<String, DisplayModeRecord>,
        supported: Vec<DisplayMode>,
        fail_apply: bool,
        fail_restore: Option<String>,
        log: Vec<String>,
    }

    #[derive(Clone, Default)]
    struct Fake(Rc<RefCell<FakeState>>);

    impl Fake {
        fn with(devices: &[(&str, DisplayMode)], supported: Vec<DisplayMode>) -> Self {
            let fake = Fake::default();
            {
                let mut state = fake.0.borrow_mut();
                for (name, mode) in devices {
                    state.current.insert(
                        (*name).to_owned(),
                        DisplayModeRecord {
                            device_name: (*name).to_owned(),
                            mode: *mode,
                            bits_per_pel: 32,
                            position_x: -1920,
                            position_y: 0,
                        },
                    );
                }
                state.supported = supported;
            }
            fake
        }

        fn mode_of(&self, name: &str) -> DisplayMode {
            self.0.borrow().current[name].mode
        }

        fn user_sets_mode(&self, name: &str, mode: DisplayMode) {
            self.0.borrow_mut().current.get_mut(name).unwrap().mode = mode;
        }
    }

    impl DisplayModeBackend for Fake {
        fn current(&mut self, name: &str) -> Result<DisplayModeRecord, DisplayModeError> {
            self.0
                .borrow()
                .current
                .get(name)
                .cloned()
                .ok_or_else(|| DisplayModeError::DeviceGone(name.to_owned()))
        }

        fn supported(&mut self, _: &str) -> Result<Vec<DisplayMode>, DisplayModeError> {
            Ok(self.0.borrow().supported.clone())
        }

        fn apply(&mut self, name: &str, mode: DisplayMode) -> Result<(), DisplayModeError> {
            let mut state = self.0.borrow_mut();
            if state.fail_apply {
                return Err(DisplayModeError::Apply("拒绝".into()));
            }
            state
                .log
                .push(format!("apply {name} {}x{}", mode.width, mode.height));
            state.current.get_mut(name).unwrap().mode = mode;
            Ok(())
        }

        fn restore(&mut self, record: &DisplayModeRecord) -> Result<(), DisplayModeError> {
            let mut state = self.0.borrow_mut();
            if state.fail_restore.as_ref() == Some(&record.device_name) {
                return Err(DisplayModeError::Apply("forced restore failure".into()));
            }
            if !state.current.contains_key(&record.device_name) {
                return Err(DisplayModeError::DeviceGone(record.device_name.clone()));
            }
            state.log.push(format!(
                "restore {} {}x{}",
                record.device_name, record.mode.width, record.mode.height
            ));
            state
                .current
                .insert(record.device_name.clone(), record.clone());
            Ok(())
        }
    }

    fn temp_store(name: &str) -> DisplayRestoreStore {
        let dir = std::env::temp_dir().join(format!(
            "miocube-display-mode-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        DisplayRestoreStore::in_dir(dir)
    }

    fn modes() -> Vec<DisplayMode> {
        vec![
            mode(3840, 2160, 60),
            mode(2560, 1440, 60),
            mode(2560, 1440, 144),
            mode(1920, 1080, 60),
            mode(1920, 1080, 144),
            mode(1280, 720, 60),
        ]
    }

    #[test]
    fn closest_mode_is_largest_fitting_with_closest_refresh() {
        let current = mode(3840, 2160, 144);
        assert_eq!(
            select_closest_mode(&modes(), current, (1920, 1080)),
            ModeChoice::Change(mode(1920, 1080, 144))
        );
        assert_eq!(
            select_closest_mode(&modes(), current, (2600, 1500)),
            ModeChoice::Change(mode(2560, 1440, 144))
        );
        assert_eq!(
            select_closest_mode(&modes(), current, (1900, 1200)),
            ModeChoice::Change(mode(1280, 720, 60))
        );
    }

    #[test]
    fn closest_mode_reports_match_and_no_match() {
        let current = mode(1920, 1080, 60);
        assert_eq!(
            select_closest_mode(&modes(), current, (1920, 1080)),
            ModeChoice::AlreadyMatches
        );
        assert_eq!(
            select_closest_mode(&modes(), current, (1920, 1200)),
            ModeChoice::AlreadyMatches
        );
        assert_eq!(
            select_closest_mode(&modes(), current, (1024, 600)),
            ModeChoice::NoMatch
        );
        assert_eq!(
            select_closest_mode(&[], current, (1920, 1080)),
            ModeChoice::NoMatch
        );
    }

    #[test]
    fn display_id_uses_trailing_number_with_hash_fallback() {
        assert_eq!(display_id_from_device_name(r"\\.\DISPLAY1"), 1);
        assert_eq!(display_id_from_device_name(r"\\.\DISPLAY12"), 12);
        let odd = display_id_from_device_name("virtual-panel");
        assert!(odd & 0x8000_0000 != 0);
        assert_eq!(odd, display_id_from_device_name("virtual-panel"));
    }

    #[test]
    fn restore_store_round_trips_atomically_and_clears() {
        let store = temp_store("store");
        assert!(store.load().unwrap().is_empty());
        let record = DisplayModeRecord {
            device_name: r"\\.\DISPLAY2".into(),
            mode: mode(2560, 1440, 144),
            bits_per_pel: 32,
            position_x: -2560,
            position_y: 10,
        };
        store.save(std::slice::from_ref(&record)).unwrap();
        assert_eq!(store.load().unwrap(), vec![record]);
        assert!(!store.path().with_extension("json.tmp").exists());
        store.clear().unwrap();
        store.clear().unwrap();
        assert!(store.load().unwrap().is_empty());
        fs::write(store.path(), b"{broken").unwrap();
        assert!(matches!(store.load(), Err(DisplayModeError::Corrupt(_))));
        store.clear().unwrap();
    }

    #[test]
    fn reuse_after_failed_removal_restores_the_users_new_mode() {
        let fake = Fake::with(&[("D1", mode(3840, 2160, 60))], modes());
        let store = temp_store("reuse");
        let mut controller = DisplayModeController::new(fake.clone(), store.clone());
        assert!(controller.apply_client_size("D1", (1920, 1080)).changed);

        // KeepHost succeeded physically; only the final unlink failed.
        controller.store.fail_clear = true;
        assert!(matches!(
            controller.restore(),
            Err(DisplayModeError::Store(_))
        ));
        assert_eq!(controller.changed_device(), None);
        assert_eq!(fake.mode_of("D1"), mode(3840, 2160, 60));
        assert!(store.path().exists());
        assert!(store.load().unwrap().is_empty());

        let user_mode = mode(2560, 1440, 60);
        fake.user_sets_mode("D1", user_mode);
        let blocked = controller.apply_client_size("D1", (1920, 1080));
        assert!(!blocked.changed);
        let notice = blocked.notice.unwrap();
        assert!(
            notice.contains("forced journal removal failure"),
            "{notice}"
        );
        assert_eq!(fake.mode_of("D1"), user_mode);

        controller.store.fail_clear = false;
        assert!(controller.apply_client_size("D1", (1920, 1080)).changed);
        assert_eq!(store.load().unwrap()[0].mode, user_mode);
        drop(controller);
        assert_eq!(fake.mode_of("D1"), user_mode);
        assert_eq!(
            fake.0.borrow().log,
            [
                "apply D1 1920x1080",
                "restore D1 3840x2160",
                "apply D1 1920x1080",
                "restore D1 2560x1440",
            ]
        );
        assert!(!store.path().exists());
    }

    #[test]
    fn startup_completion_survives_failed_removal_and_restart() {
        let mut fake = Fake::with(&[("D1", mode(3840, 2160, 60))], modes());
        let store = temp_store("restart-cleanup");
        store.save(&[fake.current("D1").unwrap()]).unwrap();
        fake.user_sets_mode("D1", mode(1920, 1080, 60));
        {
            let mut controller = DisplayModeController::new(fake.clone(), store.clone());
            controller.store.fail_clear = true;
            assert!(controller.recover().is_err());
            assert_eq!(fake.mode_of("D1"), mode(3840, 2160, 60));
            fake.user_sets_mode("D1", mode(2560, 1440, 60));
        }
        assert!(store.path().exists());
        assert!(store.load().unwrap().is_empty());

        // A new worker can also arrive before startup recovery runs.
        {
            let mut worker = DisplayModeController::new(fake.clone(), store.clone());
            worker.store.fail_clear = true;
            let blocked = worker.apply_client_size("D1", (1920, 1080));
            assert!(!blocked.changed);
            assert!(blocked.notice.unwrap().contains("尚未清理"));
        }
        let mut restarted = DisplayModeController::new(fake.clone(), store.clone());
        assert!(restarted.recover().unwrap().is_empty());
        assert!(!store.path().exists());
        assert_eq!(fake.mode_of("D1"), mode(2560, 1440, 60));
        assert_eq!(fake.0.borrow().log, ["restore D1 3840x2160"]);
    }

    #[test]
    fn failed_retirement_write_blocks_reuse_until_it_can_be_published() {
        let fake = Fake::with(&[("D1", mode(3840, 2160, 60))], modes());
        let store = temp_store("retirement-write");
        let mut controller = DisplayModeController::new(fake.clone(), store.clone());
        assert!(controller.apply_client_size("D1", (1920, 1080)).changed);
        controller.store.fail_save = true;
        assert!(controller.restore().is_err());
        assert_eq!(controller.changed_device(), None);
        assert_eq!(fake.mode_of("D1"), mode(3840, 2160, 60));
        assert_eq!(store.load().unwrap()[0].mode, mode(3840, 2160, 60));

        fake.user_sets_mode("D1", mode(2560, 1440, 60));
        let blocked = controller.apply_client_size("D1", (1920, 1080));
        assert!(!blocked.changed);
        let notice = blocked.notice.unwrap();
        assert!(notice.contains("尚未清理"), "{notice}");
        assert!(notice.contains("forced journal write failure"), "{notice}");
        assert!(controller.recover().is_err());
        assert_eq!(fake.mode_of("D1"), mode(2560, 1440, 60));
        assert_eq!(fake.0.borrow().log.len(), 2);

        controller.store.fail_save = false;
        assert!(controller.apply_client_size("D1", (1920, 1080)).changed);
        controller.restore().unwrap();
        assert_eq!(fake.mode_of("D1"), mode(2560, 1440, 60));
        assert!(!store.path().exists());
    }

    #[test]
    fn restart_retries_only_the_physically_unfinished_display() {
        let mut fake = Fake::with(
            &[("D1", mode(3840, 2160, 60)), ("D2", mode(2560, 1440, 60))],
            modes(),
        );
        let store = temp_store("restart-partial");
        let d1 = fake.current("D1").unwrap();
        let d2 = fake.current("D2").unwrap();
        store.save(&[d1, d2.clone()]).unwrap();
        fake.user_sets_mode("D1", mode(1920, 1080, 60));
        fake.user_sets_mode("D2", mode(1920, 1080, 60));
        fake.0.borrow_mut().fail_restore = Some("D2".into());
        {
            let mut controller = DisplayModeController::new(fake.clone(), store.clone());
            assert!(matches!(
                controller.recover(),
                Err(DisplayModeError::Apply(_))
            ));
            assert_eq!(store.load().unwrap(), vec![d2.clone()]);
        }
        fake.user_sets_mode("D1", mode(2560, 1440, 60));
        fake.0.borrow_mut().fail_restore = None;
        let mut restarted = DisplayModeController::new(fake.clone(), store.clone());
        assert_eq!(restarted.recover().unwrap(), vec![d2]);
        assert_eq!(fake.mode_of("D1"), mode(2560, 1440, 60));
        assert_eq!(fake.mode_of("D2"), mode(2560, 1440, 60));
        assert_eq!(
            fake.0.borrow().log,
            ["restore D1 3840x2160", "restore D2 2560x1440"]
        );
        assert!(!store.path().exists());
    }

    #[test]
    fn same_agent_retries_only_unfinished_displays_on_idle_or_keep_host() {
        for keep_host in [false, true] {
            let mut fake = Fake::with(
                &[("D1", mode(3840, 2160, 60)), ("D2", mode(2560, 1440, 60))],
                modes(),
            );
            let store = temp_store("same-agent-partial");
            let d1 = fake.current("D1").unwrap();
            store
                .save(&[d1.clone(), fake.current("D2").unwrap()])
                .unwrap();
            fake.user_sets_mode("D1", mode(1920, 1080, 60));
            fake.user_sets_mode("D2", mode(1920, 1080, 60));
            fake.0.borrow_mut().fail_restore = Some("D1".into());
            let mut controller = DisplayModeController::new(fake.clone(), store.clone());
            assert!(controller.has_pending_recovery());
            assert!(matches!(
                controller.recover(),
                Err(DisplayModeError::Apply(_))
            ));
            assert_eq!(store.load().unwrap(), vec![d1.clone()]);
            assert!(controller.has_pending_recovery());
            assert_eq!(controller.changed_device(), None);

            fake.user_sets_mode("D2", mode(1280, 720, 60));
            fake.0.borrow_mut().fail_restore = None;
            if keep_host {
                controller.restore().unwrap();
                controller.restore().unwrap();
            } else {
                assert_eq!(controller.recover().unwrap(), vec![d1]);
            }
            assert!(!controller.has_pending_recovery());
            assert_eq!(fake.mode_of("D1"), mode(3840, 2160, 60));
            assert_eq!(fake.mode_of("D2"), mode(1280, 720, 60));
            assert_eq!(
                fake.0.borrow().log,
                ["restore D2 2560x1440", "restore D1 3840x2160"]
            );
            assert!(!store.path().exists());
        }
    }

    #[test]
    fn recovery_ticks_skip_a_live_mode_until_release_even_when_it_already_matched() {
        let mut fake = Fake::with(
            &[("D1", mode(3840, 2160, 60)), ("D2", mode(2560, 1440, 60))],
            modes(),
        );
        let store = temp_store("same-agent-following");
        let d1 = fake.current("D1").unwrap();
        let d2 = fake.current("D2").unwrap();
        store.save(&[d1.clone(), d2.clone()]).unwrap();
        fake.user_sets_mode("D1", mode(1920, 1080, 60));
        fake.user_sets_mode("D2", mode(1920, 1080, 60));
        let mut controller = DisplayModeController::new(fake.clone(), store.clone());
        assert!(!controller.apply_client_size("D1", (1920, 1080)).changed);
        assert_eq!(controller.changed_device(), Some("D1"));
        assert!(controller.has_pending_recovery());
        assert_eq!(controller.recover().unwrap(), vec![d2]);
        assert_eq!(fake.mode_of("D1"), mode(1920, 1080, 60));
        assert!(!controller.has_pending_recovery());
        assert!(controller.apply_client_size("D1", (2560, 1440)).changed);
        assert!(controller.recover().unwrap().is_empty());
        assert_eq!(fake.mode_of("D1"), mode(2560, 1440, 60));
        assert_eq!(store.load().unwrap(), vec![d1.clone()]);

        fake.0.borrow_mut().fail_restore = Some("D1".into());
        assert!(controller.restore().is_err());
        assert!(controller.has_pending_recovery());
        fake.0.borrow_mut().fail_restore = None;
        assert_eq!(controller.recover().unwrap(), vec![d1]);
        assert!(!controller.has_pending_recovery());
        assert_eq!(controller.changed_device(), None);
        assert_eq!(fake.mode_of("D1"), mode(3840, 2160, 60));
        assert!(!store.path().exists());
    }

    #[test]
    fn corrupt_restore_file_blocks_mode_change_without_overwriting_it() {
        let fake = Fake::with(&[("D1", mode(3840, 2160, 60))], modes());
        let store = temp_store("corrupt-applied");
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), b"{broken").unwrap();
        let mut controller = DisplayModeController::new(fake.clone(), store.clone());

        assert!(matches!(
            controller.recover(),
            Err(DisplayModeError::Corrupt(_))
        ));
        let outcome = controller.apply_client_size("D1", (1920, 1080));
        assert!(!outcome.changed);
        assert!(outcome.notice.unwrap().contains("无法读取显示模式还原记录"));
        assert_eq!(fake.mode_of("D1"), mode(3840, 2160, 60));
        assert_eq!(fs::read(store.path()).unwrap(), b"{broken");
        store.clear().unwrap();
    }

    #[test]
    fn controller_persists_original_before_change_and_restores() {
        let fake = Fake::with(&[("D1", mode(3840, 2160, 60))], modes());
        let store = temp_store("persist");
        let mut controller = DisplayModeController::new(fake.clone(), store.clone());
        let outcome = controller.apply_client_size("D1", (1920, 1080));
        assert!(outcome.changed);
        assert!(outcome.notice.unwrap().contains("1920×1080"));
        assert_eq!(fake.mode_of("D1"), mode(1920, 1080, 60));
        let saved = store.load().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].mode, mode(3840, 2160, 60));
        assert_eq!(saved[0].position_x, -1920);
        // Same size again is a no-op and keeps the ORIGINAL record.
        assert_eq!(
            controller.apply_client_size("D1", (1920, 1080)),
            ModeOutcome::default()
        );
        assert_eq!(store.load().unwrap()[0].mode, mode(3840, 2160, 60));
        controller.restore().unwrap();
        assert_eq!(fake.mode_of("D1"), mode(3840, 2160, 60));
        assert!(store.load().unwrap().is_empty());
        assert!(controller.changed_device().is_none());
    }

    #[test]
    fn controller_restores_previous_display_before_switching() {
        let fake = Fake::with(
            &[("D1", mode(3840, 2160, 60)), ("D2", mode(2560, 1440, 60))],
            modes(),
        );
        let mut controller = DisplayModeController::new(fake.clone(), temp_store("switch"));
        assert!(controller.apply_client_size("D1", (1920, 1080)).changed);
        assert!(controller.apply_client_size("D2", (1920, 1080)).changed);
        assert_eq!(
            fake.0.borrow().log,
            vec![
                "apply D1 1920x1080",
                "restore D1 3840x2160",
                "apply D2 1920x1080",
            ]
        );
        assert_eq!(controller.changed_device(), Some("D2"));
    }

    #[test]
    fn no_match_after_a_change_reports_the_restored_mode() {
        let fake = Fake::with(&[("D1", mode(3840, 2160, 60))], modes());
        let store = temp_store("no-match-restored");
        let mut controller = DisplayModeController::new(fake.clone(), store.clone());
        assert!(controller.apply_client_size("D1", (1920, 1080)).changed);
        let outcome = controller.apply_client_size("D1", (800, 600));
        assert!(outcome.changed);
        let notice = outcome.notice.unwrap();
        assert!(notice.contains("3840×2160"), "{notice}");
        assert!(!notice.contains("保持主机分辨率 1920×1080"), "{notice}");
        assert_eq!(fake.mode_of("D1"), mode(3840, 2160, 60));
        assert!(store.load().unwrap().is_empty());
    }

    #[test]
    fn controller_keeps_host_mode_with_notice_when_nothing_fits_or_apply_fails() {
        let fake = Fake::with(&[("D1", mode(1920, 1080, 60))], modes());
        let store = temp_store("notice");
        let mut controller = DisplayModeController::new(fake.clone(), store.clone());
        let outcome = controller.apply_client_size("D1", (800, 600));
        assert!(!outcome.changed);
        assert!(outcome.notice.unwrap().contains("保持主机分辨率"));
        assert!(store.load().unwrap().is_empty());

        let fake = Fake::with(&[("D1", mode(3840, 2160, 60))], modes());
        fake.0.borrow_mut().fail_apply = true;
        let mut controller = DisplayModeController::new(fake.clone(), store.clone());
        let outcome = controller.apply_client_size("D1", (1920, 1080));
        assert!(!outcome.changed);
        assert!(outcome.notice.unwrap().contains("保持主机分辨率"));
        assert!(
            store.load().unwrap().is_empty(),
            "failed change drops its record"
        );
        assert_eq!(fake.mode_of("D1"), mode(3840, 2160, 60));
    }

    #[test]
    fn recover_restores_crash_record_and_drops_missing_displays() {
        let fake = Fake::with(&[("D1", mode(1920, 1080, 60))], modes());
        let store = temp_store("recover");
        store
            .save(&[
                DisplayModeRecord {
                    device_name: "D1".into(),
                    mode: mode(3840, 2160, 60),
                    bits_per_pel: 32,
                    position_x: 0,
                    position_y: 0,
                },
                DisplayModeRecord {
                    device_name: "GONE".into(),
                    mode: mode(1280, 720, 60),
                    bits_per_pel: 32,
                    position_x: 0,
                    position_y: 0,
                },
            ])
            .unwrap();
        let mut controller = DisplayModeController::new(fake.clone(), store.clone());
        let restored = controller.recover().unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(fake.mode_of("D1"), mode(3840, 2160, 60));
        assert!(store.load().unwrap().is_empty());
        assert!(controller.recover().unwrap().is_empty());
    }

    #[test]
    fn dropping_controller_restores_changed_display() {
        let fake = Fake::with(&[("D1", mode(3840, 2160, 60))], modes());
        let store = temp_store("drop");
        {
            let mut controller = DisplayModeController::new(fake.clone(), store.clone());
            assert!(controller.apply_client_size("D1", (1920, 1080)).changed);
        }
        assert_eq!(fake.mode_of("D1"), mode(3840, 2160, 60));
        assert!(store.load().unwrap().is_empty());
    }

    #[test]
    fn controller_preserves_unrecovered_original_record_on_same_and_other_display() {
        let store = temp_store("preserve-unrecovered");
        let original_d1 = DisplayModeRecord {
            device_name: "D1".into(),
            mode: mode(3840, 2160, 60),
            bits_per_pel: 32,
            position_x: 0,
            position_y: 0,
        };
        store.save(std::slice::from_ref(&original_d1)).unwrap();

        // Simulate startup after a failed `recover()`: D1 is still at 2560x1440,
        // while the store retains the true original 3840x2160 record.
        let fake = Fake::with(
            &[("D1", mode(2560, 1440, 60)), ("D2", mode(2560, 1440, 60))],
            modes(),
        );
        // Failed apply on D2 must not wipe D1's pending original record.
        fake.0.borrow_mut().fail_apply = true;
        let mut controller = DisplayModeController::new(fake.clone(), store.clone());
        assert!(!controller.apply_client_size("D2", (1920, 1080)).changed);
        assert_eq!(store.load().unwrap(), vec![original_d1.clone()]);

        // Successful apply on D1 must preserve 3840x2160 as the restore target
        // rather than overwriting it with the intermediate 2560x1440 mode.
        fake.0.borrow_mut().fail_apply = false;
        assert!(controller.apply_client_size("D1", (1920, 1080)).changed);
        assert_eq!(store.load().unwrap(), vec![original_d1.clone()]);
        assert_eq!(fake.mode_of("D1"), mode(1920, 1080, 60));

        controller.restore().unwrap();
        assert_eq!(fake.mode_of("D1"), mode(3840, 2160, 60));
        assert!(store.load().unwrap().is_empty());
    }

    #[test]
    fn restore_persists_remaining_records_on_partial_failure() {
        let store = temp_store("partial-restore");
        let original_d1 = DisplayModeRecord {
            device_name: "D1".into(),
            mode: mode(3840, 2160, 60),
            bits_per_pel: 32,
            position_x: 0,
            position_y: 0,
        };
        store.save(std::slice::from_ref(&original_d1)).unwrap();

        let fake = Fake::with(
            &[("D1", mode(2560, 1440, 60)), ("D2", mode(3840, 2160, 60))],
            modes(),
        );
        fake.0.borrow_mut().fail_restore = Some("D1".into());
        let mut controller = DisplayModeController::new(fake.clone(), store.clone());
        assert!(controller.apply_client_size("D2", (1920, 1080)).changed);
        assert_eq!(store.load().unwrap().len(), 2);

        // LIFO restore restores D2 first, then fails on D1 and persists only D1 back to disk.
        assert!(controller.restore().is_err());
        assert_eq!(fake.mode_of("D2"), mode(3840, 2160, 60));
        assert_eq!(store.load().unwrap(), vec![original_d1]);

        // Clearing failure allows the remaining D1 restore to succeed and clear the store.
        fake.0.borrow_mut().fail_restore = None;
        controller.restore().unwrap();
        assert_eq!(fake.mode_of("D1"), mode(3840, 2160, 60));
        assert!(store.load().unwrap().is_empty());
    }

    #[test]
    fn consecutive_target_switches_preserve_original_and_restore_to_4k() {
        let supported = vec![
            mode(3840, 2160, 144),
            mode(3840, 2160, 60),
            mode(2560, 1440, 144),
            mode(2560, 1440, 60),
            mode(1920, 1080, 144),
            mode(1920, 1080, 60),
            mode(1280, 720, 60),
        ];
        let fake = Fake::with(&[("D1", mode(3840, 2160, 144))], supported);
        let store = temp_store("consecutive-targets");
        let mut controller = DisplayModeController::new(fake.clone(), store.clone());

        let to_1440 = controller.apply_target_size("D1", (2560, 1440), "2K");
        assert!(to_1440.changed);
        assert!(to_1440.notice.unwrap().contains("2560×1440 @144Hz"));
        assert_eq!(fake.mode_of("D1"), mode(2560, 1440, 144));
        assert_eq!(store.load().unwrap()[0].mode, mode(3840, 2160, 144));

        let to_1080 = controller.apply_target_size("D1", (1920, 1080), "1080p");
        assert!(to_1080.changed);
        assert!(to_1080.notice.unwrap().contains("1920×1080 @144Hz"));
        assert_eq!(fake.mode_of("D1"), mode(1920, 1080, 144));
        // Journal must retain the original 4K mode across consecutive switches.
        assert_eq!(store.load().unwrap().len(), 1);
        assert_eq!(store.load().unwrap()[0].mode, mode(3840, 2160, 144));

        // Dropping to 720p@60 then back to 1080p keeps preferring the original 144Hz.
        assert!(controller.apply_target_size("D1", (1280, 720), "720p").changed);
        assert_eq!(fake.mode_of("D1"), mode(1280, 720, 60));
        assert!(controller.apply_target_size("D1", (1920, 1080), "1080p").changed);
        assert_eq!(fake.mode_of("D1"), mode(1920, 1080, 144));

        controller.restore().unwrap();
        assert_eq!(fake.mode_of("D1"), mode(3840, 2160, 144));
        assert!(store.load().unwrap().is_empty());
        assert_eq!(controller.changed_device(), None);
    }

    #[test]
    fn portrait_display_rotates_landscape_target_automatically() {
        let supported = vec![
            mode(2160, 3840, 60),
            mode(1440, 2560, 60),
            mode(1080, 1920, 60),
            mode(1080, 1920, 144),
        ];
        let fake = Fake::with(&[("D1", mode(2160, 3840, 60))], supported);
        let store = temp_store("portrait-rotate");
        let mut controller = DisplayModeController::new(fake.clone(), store.clone());

        let outcome = controller.apply_target_size("D1", (1920, 1080), "1080p");
        assert!(outcome.changed);
        let notice = outcome.notice.unwrap();
        assert!(notice.contains("1080×1920 @60Hz"), "{notice}");
        assert_eq!(fake.mode_of("D1"), mode(1080, 1920, 60));
        assert_eq!(store.load().unwrap()[0].mode, mode(2160, 3840, 60));

        controller.restore().unwrap();
        assert_eq!(fake.mode_of("D1"), mode(2160, 3840, 60));
        assert!(store.load().unwrap().is_empty());
    }

    #[test]
    fn preset_target_without_supported_mode_falls_back_with_encode_scaling_notice() {
        let supported = vec![mode(3840, 2160, 60), mode(2560, 1440, 60)];
        let fake = Fake::with(&[("D1", mode(3840, 2160, 60))], supported);
        let store = temp_store("preset-no-match");
        let mut controller = DisplayModeController::new(fake.clone(), store.clone());

        let outcome = controller.apply_target_size("D1", (1920, 1080), "1080p");
        assert!(!outcome.changed);
        let notice = outcome.notice.unwrap();
        assert!(notice.contains("1920×1080"), "{notice}");
        assert!(notice.contains("降级为编码缩放"), "{notice}");
        assert_eq!(fake.mode_of("D1"), mode(3840, 2160, 60));
        assert!(store.load().unwrap().is_empty());
    }

    #[test]
    fn switching_back_to_saved_original_resolution_restores_and_clears_journal() {
        let supported = vec![mode(1920, 1080, 144), mode(1280, 720, 144)];
        let fake = Fake::with(&[("D1", mode(1920, 1080, 144))], supported);
        let store = temp_store("restore-original-target");
        let mut controller = DisplayModeController::new(fake.clone(), store.clone());

        let first = controller.apply_target_size("D1", (1280, 720), "720p");
        assert!(first.changed);
        assert_eq!(fake.mode_of("D1"), mode(1280, 720, 144));
        assert_eq!(store.load().unwrap().len(), 1);

        // Requesting the original 1080p mode restores cleanly and deletes the journal.
        let back = controller.apply_target_size("D1", (1920, 1080), "1080p");
        assert!(back.changed);
        assert_eq!(fake.mode_of("D1"), mode(1920, 1080, 144));
        assert!(store.load().unwrap().is_empty());
        assert_eq!(controller.changed_device(), None);
        assert!(back.notice.unwrap().contains("已还原为原始"));
    }
}

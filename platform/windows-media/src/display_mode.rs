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
}

impl DisplayRestoreStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn in_dir(dir: impl AsRef<Path>) -> Self {
        Self::new(dir.as_ref().join(DISPLAY_RESTORE_FILE_NAME))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<Vec<DisplayModeRecord>, DisplayModeError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let file: RestoreFile = serde_json::from_slice(&bytes)?;
        Ok(file.records)
    }

    /// Writes `records` via temp file + fsync + rename so a crash never leaves
    /// a truncated record.
    pub fn save(&self, records: &[DisplayModeRecord]) -> Result<(), DisplayModeError> {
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
            let mut file = OpenOptions::new().write(true).create_new(true).open(&temp)?;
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

pub struct DisplayModeController<B: DisplayModeBackend> {
    backend: B,
    store: DisplayRestoreStore,
    saved: Vec<DisplayModeRecord>,
    cleanup_pending: bool,
}

impl<B: DisplayModeBackend> DisplayModeController<B> {
    pub fn new(backend: B, store: DisplayRestoreStore) -> Self {
        Self {
            backend,
            store,
            saved: Vec::new(),
            cleanup_pending: false,
        }
    }

    /// Device whose mode this controller changed and has not yet restored.
    pub fn changed_device(&self) -> Option<&str> {
        self.saved.last().map(|record| record.device_name.as_str())
    }

    /// Startup recovery: restores whatever a previous (crashed) run left in the
    /// restore file, then clears the file. Records for displays that no longer
    /// exist are dropped. Returns the restored records.
    pub fn recover(&mut self) -> Result<Vec<DisplayModeRecord>, DisplayModeError> {
        let records = self.store.load()?;
        let mut restored = Vec::new();
        let mut first_error = None;
        let mut pending = Vec::new();
        for record in records.into_iter().rev() {
            match self.backend.restore(&record) {
                Ok(()) => restored.push(record),
                Err(DisplayModeError::DeviceGone(_)) => {}
                Err(error) => {
                    first_error.get_or_insert(error);
                    pending.push(record);
                }
            }
        }
        if let Some(error) = first_error {
            pending.reverse();
            self.store.save(&pending)?;
            return Err(error);
        }
        self.store.clear()?;
        Ok(restored)
    }

    /// Applies the closest host mode that fits the viewer's physical monitor.
    /// Any previously changed other display is restored FIRST.
    pub fn apply_client_size(&mut self, device_name: &str, client: (u32, u32)) -> ModeOutcome {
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
            Err(error) => return failed_notice(error),
        };
        let supported = match self.backend.supported(device_name) {
            Ok(modes) => modes,
            Err(error) => return failed_notice(error),
        };
        match select_closest_mode(&supported, current.mode, client) {
            ModeChoice::AlreadyMatches => ModeOutcome::default(),
            ModeChoice::NoMatch => {
                let had_change = !self.saved.is_empty();
                let undone = had_change && self.restore().is_ok();
                // Report the mode the display actually has after the undo.
                let shown = if undone {
                    self.backend
                        .current(device_name)
                        .map_or(current.mode, |record| record.mode)
                } else {
                    current.mode
                };
                ModeOutcome {
                    changed: undone,
                    notice: Some(format!(
                        "主机显示器没有不大于观看端 {}×{} 的分辨率，保持主机分辨率 {}×{}",
                        client.0, client.1, shown.width, shown.height
                    )),
                }
            }
            ModeChoice::Change(mode) => {
                let newly_saved = self.saved.is_empty();
                let mut preexisting = Vec::new();
                if newly_saved {
                    // Seed from the restore store so an unrecovered original
                    // mode left by a failed `recover()` is never overwritten.
                    preexisting = match self.store.load() {
                        Ok(records) => records,
                        Err(error) => {
                            return ModeOutcome {
                                changed: false,
                                notice: Some(format!(
                                    "无法读取显示模式还原记录，保持主机分辨率：{error}"
                                )),
                            };
                        }
                    };
                    let mut records = preexisting.clone();
                    if !records
                        .iter()
                        .any(|record| record.device_name == current.device_name)
                    {
                        records.push(current.clone());
                    }
                    // Persist the original BEFORE touching the display.
                    if let Err(error) = self.store.save(&records) {
                        return ModeOutcome {
                            changed: false,
                            notice: Some(format!(
                                "无法写入显示模式还原记录，保持主机分辨率：{error}"
                            )),
                        };
                    }
                    self.saved = records;
                    self.cleanup_pending = false;
                }
                match self.backend.apply(device_name, mode) {
                    Ok(()) => ModeOutcome {
                        changed: true,
                        notice: Some(format!(
                            "主机分辨率已切换为 {}×{} @{}Hz（观看端 {}×{}）",
                            mode.width, mode.height, mode.refresh_hz, client.0, client.1
                        )),
                    },
                    Err(error) => {
                        if newly_saved {
                            self.saved.clear();
                            if preexisting.is_empty() {
                                let _ = self.store.clear();
                            } else {
                                let _ = self.store.save(&preexisting);
                            }
                        }
                        failed_notice(error)
                    }
                }
            }
        }
    }

    /// Restores every display this controller changed, then clears the record.
    pub fn restore(&mut self) -> Result<(), DisplayModeError> {
        if self.saved.is_empty() {
            if self.cleanup_pending {
                self.store.clear()?;
                self.cleanup_pending = false;
            }
            // Nothing of ours to undo; a crash record is owned by `recover`.
            return Ok(());
        }
        let mut popped = false;
        while let Some(record) = self.saved.last().cloned() {
            match self.backend.restore(&record) {
                Ok(()) | Err(DisplayModeError::DeviceGone(_)) => {
                    self.saved.pop();
                    popped = true;
                }
                Err(error) => {
                    if popped {
                        let _ = self.store.save(&self.saved);
                    }
                    return Err(error);
                }
            }
        }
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
}

impl<B: DisplayModeBackend> Drop for DisplayModeController<B> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

fn failed_notice(error: DisplayModeError) -> ModeOutcome {
    ModeOutcome {
        changed: false,
        notice: Some(format!("无法切换主机分辨率，保持主机分辨率：{error}")),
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
        struct FailDeviceRestore {
            inner: Fake,
            fail_device: String,
        }
        impl DisplayModeBackend for FailDeviceRestore {
            fn current(&mut self, device_name: &str) -> Result<DisplayModeRecord, DisplayModeError> {
                self.inner.current(device_name)
            }
            fn supported(&mut self, device_name: &str) -> Result<Vec<DisplayMode>, DisplayModeError> {
                self.inner.supported(device_name)
            }
            fn apply(&mut self, device_name: &str, mode: DisplayMode) -> Result<(), DisplayModeError> {
                self.inner.apply(device_name, mode)
            }
            fn restore(&mut self, record: &DisplayModeRecord) -> Result<(), DisplayModeError> {
                if record.device_name == self.fail_device {
                    return Err(DisplayModeError::Apply("forced restore failure".into()));
                }
                self.inner.restore(record)
            }
        }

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
        let backend = FailDeviceRestore {
            inner: fake.clone(),
            fail_device: "D1".into(),
        };
        let mut controller = DisplayModeController::new(backend, store.clone());
        assert!(controller.apply_client_size("D2", (1920, 1080)).changed);
        assert_eq!(store.load().unwrap().len(), 2);

        // LIFO restore restores D2 first, then fails on D1 and persists only D1 back to disk.
        assert!(controller.restore().is_err());
        assert_eq!(fake.mode_of("D2"), mode(3840, 2160, 60));
        assert_eq!(store.load().unwrap(), vec![original_d1]);

        // Clearing failure allows the remaining D1 restore to succeed and clear the store.
        controller.backend.fail_device.clear();
        controller.restore().unwrap();
        assert_eq!(fake.mode_of("D1"), mode(3840, 2160, 60));
        assert!(store.load().unwrap().is_empty());
    }
}

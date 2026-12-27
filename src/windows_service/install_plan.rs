//! Reconcile one authority's inventory at a time. Always inventory again on
//! retry: the failed operation (or another administrator) may have made progress.

use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
};

use crate::windows_service::ServiceConfig;

/// Windows `Run` registry value name used for non-elevated per-user autostart.
pub const DESKTOP_AUTOSTART_VALUE_NAME: &str = "MioCube";
/// Linux XDG autostart desktop entry filename under `$XDG_CONFIG_HOME/autostart/`.
pub const LINUX_AUTOSTART_DESKTOP_FILENAME: &str = "miocube.desktop";

/// Render an XDG autostart `.desktop` entry launching `exe_path` into tray.
pub fn render_linux_autostart_desktop_entry(exe_path: &Path) -> String {
    let escaped = escape_desktop_exec_arg(&exe_path.to_string_lossy());
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=MioCube\n\
         Comment=MioCube Desktop Agent\n\
         Exec={escaped} --tray\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n"
    )
}

fn escape_desktop_exec_arg(raw: &str) -> String {
    let needs_quote = raw.is_empty()
        || raw
            .chars()
            .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | '\\' | '$' | '`' | ';'));
    if !needs_quote {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        if matches!(ch, '"' | '\\' | '$' | '`') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

/// Format the Windows `HKCU\...\Run` command line for desktop companion autostart.
pub fn desktop_autostart_windows_command_line(exe_path: &Path) -> String {
    let raw = exe_path.to_string_lossy();
    let trimmed = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    format!("\"{}\" --tray", trimmed.replace('"', ""))
}

/// Hermetic helper: query whether Linux XDG desktop autostart is enabled inside `config_dir`
/// (the directory corresponding to `$XDG_CONFIG_HOME` / `~/.config`).
pub fn query_linux_desktop_autostart_in(config_dir: &Path) -> Result<bool, String> {
    let entry_path = config_dir
        .join("autostart")
        .join(LINUX_AUTOSTART_DESKTOP_FILENAME);
    match std::fs::read_to_string(&entry_path) {
        Ok(content) => {
            let disabled = content.lines().any(|line| {
                let trimmed = line.trim();
                trimmed.eq_ignore_ascii_case("Hidden=true")
                    || trimmed.eq_ignore_ascii_case("X-GNOME-Autostart-enabled=false")
            });
            Ok(!disabled && !content.trim().is_empty())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("read {}: {error}", entry_path.display())),
    }
}

/// Hermetic helper: enable or disable Linux XDG desktop autostart inside `config_dir`.
pub fn set_linux_desktop_autostart_in(
    config_dir: &Path,
    enabled: bool,
    exe_path: Option<&Path>,
) -> Result<bool, String> {
    let autostart_dir = config_dir.join("autostart");
    let entry_path = autostart_dir.join(LINUX_AUTOSTART_DESKTOP_FILENAME);
    if !enabled {
        match std::fs::remove_file(&entry_path) {
            Ok(()) => return Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(format!("remove {}: {error}", entry_path.display())),
        }
    }
    let resolved = resolve_autostart_executable(exe_path)?;
    std::fs::create_dir_all(&autostart_dir)
        .map_err(|error| format!("create {}: {error}", autostart_dir.display()))?;
    let contents = render_linux_autostart_desktop_entry(&resolved);
    std::fs::write(&entry_path, contents)
        .map_err(|error| format!("write {}: {error}", entry_path.display()))?;
    Ok(true)
}

/// Hermetic helper (Option A): evaluate Windows current-user desktop companion
/// autostart state.
///
/// The background Windows Service stays installer-managed and never causes this
/// toggle to read true when the user has disabled desktop companion autostart.
/// `read_run_value` reads the per-user `HKCU\...\Run\MioCube` entry (or the
/// installer-managed `HKLM\...\Run\MioCube` entry when approved); the second
/// parameter is kept for signature compatibility and is intentionally ignored
/// so background `SERVICE_AUTO_START` never overrides the desktop UI toggle.
pub fn query_windows_desktop_autostart_with<FRun, FService>(
    read_run_value: FRun,
    _service_auto_start: FService,
) -> Result<bool, String>
where
    FRun: FnOnce() -> Result<Option<String>, String>,
    FService: FnOnce() -> Result<bool, String>,
{
    Ok(read_run_value()?.is_some_and(|value| !value.trim().is_empty()))
}

/// Hermetic helper: update Windows per-user HKCU `Run` autostart value using
/// injectable registry write/delete callbacks (never requires UAC elevation).
pub fn set_windows_desktop_autostart_with<FWrite, FDelete>(
    enabled: bool,
    exe_path: Option<&Path>,
    write_run_value: FWrite,
    delete_run_value: FDelete,
) -> Result<bool, String>
where
    FWrite: FnOnce(&str) -> Result<(), String>,
    FDelete: FnOnce() -> Result<(), String>,
{
    if !enabled {
        delete_run_value()?;
        return Ok(false);
    }
    let resolved = resolve_autostart_executable(exe_path)?;
    let command = desktop_autostart_windows_command_line(&resolved);
    write_run_value(&command)?;
    Ok(true)
}

fn resolve_autostart_executable(exe_path: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = exe_path {
        if path.as_os_str().is_empty() {
            return Err("autostart executable path cannot be empty".into());
        }
        return Ok(path.to_path_buf());
    }
    std::env::current_exe().map_err(|error| format!("resolve current executable: {error}"))
}

#[cfg(target_os = "linux")]
fn linux_xdg_config_dir() -> Result<PathBuf, String> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Ok(PathBuf::from(xdg));
    }
    let home = std::env::var_os("HOME").ok_or("HOME environment variable is not set")?;
    Ok(PathBuf::from(home).join(".config"))
}

#[cfg(windows)]
mod windows_desktop_autostart {
    use windows::{
        Win32::{
            Foundation::{ERROR_FILE_NOT_FOUND, NO_ERROR},
            System::{
                Registry::{
                    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE,
                    REG_BINARY, REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RegCloseKey,
                    RegCreateKeyExW, RegDeleteKeyValueW, RegOpenKeyExW, RegQueryValueExW,
                    RegSetValueExW,
                },
                RemoteDesktop::ProcessIdToSessionId,
                Threading::GetCurrentProcessId,
            },
        },
        core::PCWSTR,
    };

    use super::DESKTOP_AUTOSTART_VALUE_NAME;

    const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const STARTUP_APPROVED_RUN_SUBKEY: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
    const STARTUP_APPROVED_ENABLED: [u8; 12] = [0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    const STARTUP_APPROVED_DISABLED: [u8; 12] = [0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

    struct RegKeyGuard(HKEY);
    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }

    pub(super) fn is_session_zero() -> bool {
        let mut session_id: u32 = 1;
        let ok = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session_id) }.is_ok();
        ok && session_id == 0
    }

    fn encode_wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn read_run_value_in(root: HKEY) -> Result<Option<String>, String> {
        let subkey = encode_wide(RUN_SUBKEY);
        let mut key = HKEY::default();
        let open = unsafe {
            RegOpenKeyExW(
                root,
                PCWSTR(subkey.as_ptr()),
                None,
                KEY_QUERY_VALUE,
                &mut key,
            )
        };
        if open == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if open != NO_ERROR {
            return Err(format!("RegOpenKeyExW(Run): error {}", open.0));
        }
        let key = RegKeyGuard(key);
        let name = encode_wide(DESKTOP_AUTOSTART_VALUE_NAME);
        let mut kind = REG_VALUE_TYPE::default();
        let mut len = 0u32;
        let probe = unsafe {
            RegQueryValueExW(
                key.0,
                PCWSTR(name.as_ptr()),
                None,
                Some(&mut kind),
                None,
                Some(&mut len),
            )
        };
        if probe == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if probe != NO_ERROR || kind != REG_SZ || len > 131_072 {
            return Err(format!("RegQueryValueExW(Run): error {}", probe.0));
        }
        let mut buf = vec![0u16; (len as usize).div_ceil(2)];
        let read = unsafe {
            RegQueryValueExW(
                key.0,
                PCWSTR(name.as_ptr()),
                None,
                Some(&mut kind),
                Some(buf.as_mut_ptr().cast()),
                Some(&mut len),
            )
        };
        if read != NO_ERROR || kind != REG_SZ || len % 2 != 0 {
            return Err(format!("RegQueryValueExW(Run) read: error {}", read.0));
        }
        buf.truncate(len as usize / 2);
        if buf.last() == Some(&0) {
            buf.pop();
        }
        String::from_utf16(&buf)
            .map(Some)
            .map_err(|error| error.to_string())
    }

    fn read_startup_approved_enabled() -> Result<Option<bool>, String> {
        let subkey = encode_wide(STARTUP_APPROVED_RUN_SUBKEY);
        let mut key = HKEY::default();
        let open = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                None,
                KEY_QUERY_VALUE,
                &mut key,
            )
        };
        if open == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if open != NO_ERROR {
            return Err(format!("RegOpenKeyExW(StartupApproved): error {}", open.0));
        }
        let key = RegKeyGuard(key);
        let name = encode_wide(DESKTOP_AUTOSTART_VALUE_NAME);
        let mut kind = REG_VALUE_TYPE::default();
        let mut buf = [0u8; 32];
        let mut len = buf.len() as u32;
        let read = unsafe {
            RegQueryValueExW(
                key.0,
                PCWSTR(name.as_ptr()),
                None,
                Some(&mut kind),
                Some(buf.as_mut_ptr()),
                Some(&mut len),
            )
        };
        if read == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if read != NO_ERROR || kind != REG_BINARY || len == 0 {
            return Ok(None);
        }
        // Windows StartupApproved convention: even first byte (0x02/0x06) = enabled,
        // odd first byte (0x03/0x07) = disabled.
        Ok(Some(buf[0] % 2 == 0))
    }

    fn write_startup_approved(enabled: bool) -> Result<(), String> {
        let subkey = encode_wide(STARTUP_APPROVED_RUN_SUBKEY);
        let name = encode_wide(DESKTOP_AUTOSTART_VALUE_NAME);
        let payload = if enabled {
            &STARTUP_APPROVED_ENABLED
        } else {
            &STARTUP_APPROVED_DISABLED
        };
        let mut key = HKEY::default();
        unsafe {
            let created = RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut key,
                None,
            );
            if created != NO_ERROR {
                return Err(format!("RegCreateKeyExW(StartupApproved): error {}", created.0));
            }
            let key = RegKeyGuard(key);
            let written = RegSetValueExW(
                key.0,
                PCWSTR(name.as_ptr()),
                None,
                REG_BINARY,
                Some(payload),
            );
            if written != NO_ERROR {
                return Err(format!("RegSetValueExW(StartupApproved): error {}", written.0));
            }
        }
        Ok(())
    }

    pub(super) fn read_effective_companion_run_value() -> Result<Option<String>, String> {
        if is_session_zero() {
            return Err("Session-0 service does not own per-user desktop autostart".into());
        }
        let approved = read_startup_approved_enabled()?;
        if approved == Some(false) {
            return Ok(None);
        }
        if let Some(hkcu) = read_run_value_in(HKEY_CURRENT_USER)?
            && !hkcu.trim().is_empty()
        {
            return Ok(Some(hkcu));
        }
        if let Some(hklm) = read_run_value_in(HKEY_LOCAL_MACHINE)?
            && !hklm.trim().is_empty()
        {
            return Ok(Some(hklm));
        }
        Ok(None)
    }

    pub(super) fn write_companion_autostart(command: &str) -> Result<(), String> {
        if is_session_zero() {
            return Err("Session-0 service cannot toggle per-user desktop autostart".into());
        }
        let has_hklm = read_run_value_in(HKEY_LOCAL_MACHINE)?
            .is_some_and(|v| !v.trim().is_empty());
        if has_hklm {
            // Installer-managed HKLM\...\Run entry: approve for current user via
            // StartupApproved\Run without needing UAC elevation.
            write_startup_approved(true)?;
            let _ = delete_hkcu_run_value();
            return Ok(());
        }
        let subkey = encode_wide(RUN_SUBKEY);
        let name = encode_wide(DESKTOP_AUTOSTART_VALUE_NAME);
        let bytes: Vec<u8> = encode_wide(command)
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect();
        let mut key = HKEY::default();
        unsafe {
            let created = RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut key,
                None,
            );
            if created != NO_ERROR {
                return Err(format!("RegCreateKeyExW(HKCU Run): error {}", created.0));
            }
            let key = RegKeyGuard(key);
            let written = RegSetValueExW(
                key.0,
                PCWSTR(name.as_ptr()),
                None,
                REG_SZ,
                Some(&bytes),
            );
            if written != NO_ERROR {
                return Err(format!("RegSetValueExW(HKCU Run): error {}", written.0));
            }
        }
        let _ = write_startup_approved(true);
        Ok(())
    }

    pub(super) fn delete_companion_autostart() -> Result<(), String> {
        if is_session_zero() {
            return Err("Session-0 service cannot toggle per-user desktop autostart".into());
        }
        let has_hklm = read_run_value_in(HKEY_LOCAL_MACHINE)?
            .is_some_and(|v| !v.trim().is_empty());
        if has_hklm {
            write_startup_approved(false)?;
        }
        delete_hkcu_run_value()
    }

    fn delete_hkcu_run_value() -> Result<(), String> {
        let subkey = encode_wide(RUN_SUBKEY);
        let name = encode_wide(DESKTOP_AUTOSTART_VALUE_NAME);
        let result = unsafe {
            RegDeleteKeyValueW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                PCWSTR(name.as_ptr()),
            )
        };
        if result != NO_ERROR && result != ERROR_FILE_NOT_FOUND {
            return Err(format!("RegDeleteKeyValueW(HKCU Run): error {}", result.0));
        }
        Ok(())
    }
}

/// Query whether MioCube desktop companion autostart is currently enabled for
/// this interactive user (Option A: Windows Session-1 checks per-user
/// `StartupApproved\Run` + `HKCU`/`HKLM` Run without falling back to the
/// installer-managed Windows Service; Session-0 returns an error so callers
/// omit the field; Linux checks `$XDG_CONFIG_HOME/autostart/miocube.desktop`).
pub fn query_desktop_autostart_enabled() -> Result<bool, String> {
    #[cfg(windows)]
    {
        query_windows_desktop_autostart_with(
            windows_desktop_autostart::read_effective_companion_run_value,
            || Ok(false),
        )
    }
    #[cfg(target_os = "linux")]
    {
        let config_dir = linux_xdg_config_dir()?;
        query_linux_desktop_autostart_in(&config_dir)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Ok(false)
    }
}

/// Enable or disable non-elevated per-user desktop companion autostart (Option A).
///
/// - On Windows (Session 1): toggles `StartupApproved\Run` when the installer's
///   `HKLM\...\Run\MioCube` entry is present, or writes/removes
///   `HKCU\...\Run\MioCube` with `--tray` in standalone mode. Never touches the
///   background Windows Service or SYSTEM's `HKCU` in Session 0.
/// - On Linux: writes or removes `$XDG_CONFIG_HOME/autostart/miocube.desktop`.
pub fn set_desktop_autostart_enabled(
    enabled: bool,
    exe_path: Option<&Path>,
) -> Result<bool, String> {
    #[cfg(windows)]
    {
        set_windows_desktop_autostart_with(
            enabled,
            exe_path,
            windows_desktop_autostart::write_companion_autostart,
            windows_desktop_autostart::delete_companion_autostart,
        )
    }
    #[cfg(target_os = "linux")]
    {
        let config_dir = linux_xdg_config_dir()?;
        set_linux_desktop_autostart_in(&config_dir, enabled, exe_path)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (enabled, exe_path);
        Err("desktop autostart toggle is not supported on this platform".into())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InstallScope {
    Machine,
    User,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InstallOperation {
    Install,
    Repair,
    Uninstall,
}

impl InstallOperation {
    pub fn plan(self, desired: &InstallationSpec, actual: &InstallInventory) -> InstallPlan {
        match self {
            Self::Install => plan_install(desired, actual),
            Self::Repair => plan_repair(desired, actual),
            Self::Uninstall => plan_uninstall(desired, actual),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstallationSpec {
    pub config: ServiceConfig,
    pub executable: PathBuf,
    pub display_name: String,
    pub companion_autostart: bool,
    pub share_entry: bool,
}

impl InstallationSpec {
    pub fn new(config: ServiceConfig, executable: PathBuf) -> Self {
        let production = !config.is_custom_service_name();
        Self {
            display_name: config.display_name(),
            config,
            executable,
            companion_autostart: production,
            share_entry: production,
        }
    }

    pub fn command(&self) -> String {
        self.config.service_command_line(&self.executable)
    }

    pub fn tray_command(&self) -> String {
        ServiceConfig::tray_autostart_command_line(&self.executable)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DataDirectory {
    #[default]
    Missing,
    Existing,
    /// Verified with a live directory guard, not just a successful stat.
    Secured,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ServiceState {
    #[default]
    Stopped,
    Active,
    StopPending,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ServiceInventory {
    pub command: String,
    pub display_name: String,
    pub auto_start_own_process_as_system: bool,
    pub query_status_granted: bool,
    pub restart_actions_match: bool,
    pub recover_non_crash: bool,
    pub state: ServiceState,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MachineInventory {
    pub service: Option<ServiceInventory>,
    pub data: DataDirectory,
    pub sas_policy: Option<u32>,
    pub tray_command: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ShellField {
    Server,
    ThreadingModel,
    Title,
    MultiSelect,
    Handler,
}

impl ShellField {
    // Publish the handler only after the class and verb metadata are ready.
    pub const ORDER: [Self; 5] = [
        Self::Server,
        Self::ThreadingModel,
        Self::Title,
        Self::MultiSelect,
        Self::Handler,
    ];

    pub fn value(self, spec: &InstallationSpec) -> String {
        match self {
            Self::Server => {
                // Windows inventory must also compare correctly on a Unix host.
                let path = spec.executable.to_string_lossy();
                let start = path.rfind(['\\', '/']).map_or(0, |i| i + 1);
                format!("{}miocube_share_shell.dll", &path[..start])
            }
            Self::ThreadingModel => "Apartment".into(),
            Self::Title => "发送到 MioCube".into(),
            Self::MultiSelect => "Player".into(),
            Self::Handler => "{D2C58F67-6B8F-4A36-B346-8D05B9152D70}".into(),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UserInventory {
    pub fields: BTreeMap<ShellField, String>,
    // A failed value write may still have created the key.
    pub verb: bool,
    pub server: bool,
    pub class: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InstallInventory {
    Machine(MachineInventory),
    User(UserInventory),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InstallStep {
    Inventory,
    PrepareData,
    CreateService,
    UpdateService,
    GrantQueryStatus,
    SetFailureActions,
    SetFailureFlag,
    SetSas { from: Option<u32>, to: Option<u32> },
    RegisterTray,
    StopService,
    WaitForStop,
    DeleteService,
    RemoveTray,
    RegisterShell(ShellField),
    RemoveVerb,
    RemoveServer,
    RemoveClass,
}

use InstallStep::*;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstallPlan {
    desired: InstallationSpec,
    scope: InstallScope,
    steps: Vec<InstallStep>,
}

pub fn plan_install(desired: &InstallationSpec, actual: &InstallInventory) -> InstallPlan {
    reconcile(desired, actual, false)
}

/// Repair also recreates a service compensated by a failed first install.
pub fn plan_repair(desired: &InstallationSpec, actual: &InstallInventory) -> InstallPlan {
    reconcile(desired, actual, false)
}

pub fn plan_uninstall(desired: &InstallationSpec, actual: &InstallInventory) -> InstallPlan {
    reconcile(desired, actual, true)
}

fn reconcile(
    desired: &InstallationSpec,
    actual: &InstallInventory,
    uninstall: bool,
) -> InstallPlan {
    let mut steps = Vec::new();
    let production = !desired.config.is_custom_service_name();
    let scope = match actual {
        InstallInventory::Machine(machine) => {
            if uninstall {
                if let Some(service) = &machine.service {
                    if service.state == ServiceState::Active {
                        steps.push(StopService);
                    }
                    if service.state != ServiceState::Stopped {
                        steps.push(WaitForStop);
                    }
                    steps.push(DeleteService);
                }
            } else {
                plan_service(desired, machine, &mut steps);
            }
            if production {
                if uninstall || !desired.companion_autostart {
                    if machine.tray_command.is_some() {
                        steps.push(RemoveTray);
                    }
                } else if machine.tray_command.as_ref() != Some(&desired.tray_command()) {
                    steps.push(RegisterTray);
                }
            }
            InstallScope::Machine
        }
        InstallInventory::User(user) => {
            if production && (uninstall || !desired.share_entry) {
                if user.verb {
                    steps.push(RemoveVerb);
                }
                if user.server {
                    steps.push(RemoveServer);
                }
                if user.class {
                    steps.push(RemoveClass);
                }
            } else if production {
                for field in ShellField::ORDER {
                    if user.fields.get(&field) != Some(&field.value(desired)) {
                        steps.push(RegisterShell(field));
                    }
                }
            }
            InstallScope::User
        }
    };
    InstallPlan {
        desired: desired.clone(),
        scope,
        steps,
    }
}

fn plan_service(
    desired: &InstallationSpec,
    machine: &MachineInventory,
    steps: &mut Vec<InstallStep>,
) {
    if machine.data != DataDirectory::Secured {
        steps.push(PrepareData);
    }
    plan_registration_steps(desired, machine, true, steps);
    if !matches!(machine.sas_policy, Some(1 | 3)) {
        steps.push(SetSas {
            from: machine.sas_policy,
            to: Some(if machine.sas_policy == Some(2) { 3 } else { 1 }),
        });
    }
}

/// Restore registration without executing the old host or touching shared
/// policy, autostart, or the data directory. The SCM adapter must first
/// confirm stopped state and ownership on the exact service handle.
#[cfg(any(windows, test))]
pub(crate) fn plan_restore_registration(
    desired: &InstallationSpec,
    machine: &MachineInventory,
) -> InstallPlan {
    let mut steps = Vec::new();
    plan_registration_steps(desired, machine, false, &mut steps);
    InstallPlan {
        desired: desired.clone(),
        scope: InstallScope::Machine,
        steps,
    }
}

fn plan_registration_steps(
    desired: &InstallationSpec,
    machine: &MachineInventory,
    repair_config: bool,
    steps: &mut Vec<InstallStep>,
) {
    let fresh = ServiceInventory::default();
    let service = match &machine.service {
        None => {
            steps.push(CreateService);
            &fresh
        }
        Some(existing) => {
            if repair_config
                && (existing.command != desired.command()
                    || existing.display_name != desired.display_name
                    || !existing.auto_start_own_process_as_system)
            {
                steps.push(UpdateService);
            }
            existing
        }
    };
    if !service.query_status_granted {
        steps.push(GrantQueryStatus);
    }
    if !service.restart_actions_match {
        steps.push(SetFailureActions);
    }
    if !service.recover_non_crash {
        steps.push(SetFailureFlag);
    }
}

/// A successful CreateService must mean exclusive ownership of the new
/// service handle. Never turn a racing "already exists" into success.
pub trait InstallExecutor {
    fn scope(&self) -> InstallScope;
    fn apply(&mut self, step: InstallStep, desired: &InstallationSpec) -> Result<(), String>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InstallOutcome {
    Completed {
        applied: Vec<InstallStep>,
    },
    Partial {
        applied: Vec<InstallStep>,
        compensated: Vec<InstallStep>,
        resume_at: InstallStep,
        cause: String,
    },
}

impl InstallOutcome {
    pub fn inventory_error(cause: String) -> Self {
        Self::Partial {
            applied: vec![],
            compensated: vec![],
            resume_at: Inventory,
            cause,
        }
    }

    pub fn into_result(self) -> Result<(), String> {
        match self {
            Self::Completed { .. } => Ok(()),
            Self::Partial { .. } => Err(self.to_string()),
        }
    }
}

impl fmt::Display for InstallOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Completed { applied } => write!(f, "Completed applied={applied:?}"),
            Self::Partial {
                applied,
                compensated,
                resume_at,
                cause,
            } => write!(
                f,
                "Partial applied={applied:?} compensated={compensated:?} resume_at={resume_at:?} cause={cause}"
            ),
        }
    }
}

impl InstallPlan {
    pub fn scope(&self) -> InstallScope {
        self.scope
    }

    pub fn steps(&self) -> &[InstallStep] {
        &self.steps
    }

    pub fn execute(&self, executor: &mut impl InstallExecutor) -> InstallOutcome {
        if executor.scope() != self.scope {
            return InstallOutcome::inventory_error("wrong installation scope".into());
        }
        let mut applied = Vec::new();
        for &step in &self.steps {
            if let Err(error) = executor.apply(step, &self.desired) {
                let mut cause = format!("{step:?}: {error}");
                let mut compensated = Vec::new();
                let mut resume_at = step;
                if let Some(created) = applied.iter().position(|&s| s == CreateService) {
                    // The tray write is last. Only SAS can precede a later
                    // failure outside the newly owned service object.
                    if let Some(&SetSas { from, to }) = applied.last() {
                        let undo = SetSas { from: to, to: from };
                        match executor.apply(undo, &self.desired) {
                            Ok(()) => {
                                resume_at = SetSas { from, to };
                                compensated.push(resume_at);
                            }
                            Err(err) => cause.push_str(&format!("; SAS rollback failed: {err}")),
                        }
                    }
                    match executor.apply(DeleteService, &self.desired) {
                        Ok(()) => {
                            // Deleting this handle undoes its DACL and recovery
                            // configuration together. Never remove machine data.
                            for &owned in applied[created..].iter().rev() {
                                if !matches!(owned, SetSas { .. }) {
                                    compensated.push(owned);
                                }
                            }
                            resume_at = CreateService;
                        }
                        Err(err) => {
                            cause.push_str(&format!("; DeleteService rollback failed: {err}"))
                        }
                    }
                }
                return InstallOutcome::Partial {
                    applied,
                    compensated,
                    resume_at,
                    cause,
                };
            }
            applied.push(step);
        }
        InstallOutcome::Completed { applied }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use InstallOperation::{Install, Repair, Uninstall};

    const ENABLE: InstallStep = SetSas {
        from: None,
        to: Some(1),
    };

    fn spec() -> InstallationSpec {
        InstallationSpec::new(
            ServiceConfig::new(None, Some(r"C:\Program Data\MioCube".into())).unwrap(),
            r"C:\Program Files\MioCube\MioCube-Onboarding.exe".into(),
        )
    }

    struct Fake {
        actual: InstallInventory,
        faults: Vec<InstallStep>,
    }

    impl Fake {
        fn new(actual: InstallInventory) -> Self {
            Self {
                actual,
                faults: vec![],
            }
        }

        fn run(&mut self, op: InstallOperation, desired: &InstallationSpec) -> InstallOutcome {
            op.plan(desired, &self.actual).execute(self)
        }

        fn machine(&self) -> &MachineInventory {
            let InstallInventory::Machine(machine) = &self.actual else {
                panic!("expected machine inventory")
            };
            machine
        }
    }

    #[test]
    fn registration_rollback_replays_without_touching_shared_policy() {
        let desired = spec();
        let initial = MachineInventory {
            data: DataDirectory::Secured,
            sas_policy: Some(2),
            tray_command: Some("existing startup entry".into()),
            ..Default::default()
        };
        let mut machine = Fake::new(InstallInventory::Machine(initial));
        let restore = plan_restore_registration(&desired, machine.machine());
        assert_eq!(
            restore.steps(),
            &[
                CreateService,
                GrantQueryStatus,
                SetFailureActions,
                SetFailureFlag
            ]
        );
        restore.execute(&mut machine).into_result().unwrap();
        assert_eq!(machine.machine().sas_policy, Some(2));
        assert_eq!(
            machine.machine().tray_command.as_deref(),
            Some("existing startup entry")
        );
        let replay = plan_restore_registration(&desired, machine.machine());
        assert!(replay.steps().is_empty());
        replay.execute(&mut machine).into_result().unwrap();
        assert_eq!(
            machine.machine().service.as_ref().unwrap().state,
            ServiceState::Stopped
        );
    }

    fn failure(step: InstallStep) -> &'static str {
        match step {
            WaitForStop => "stop timeout",
            RegisterShell(ShellField::Handler) => "user cancelled",
            _ => "injected failure",
        }
    }

    impl InstallExecutor for Fake {
        fn scope(&self) -> InstallScope {
            match &self.actual {
                InstallInventory::Machine(_) => InstallScope::Machine,
                InstallInventory::User(_) => InstallScope::User,
            }
        }

        fn apply(&mut self, step: InstallStep, desired: &InstallationSpec) -> Result<(), String> {
            if self.faults.contains(&step) {
                return Err(failure(step).into());
            }
            match &mut self.actual {
                InstallInventory::Machine(m) => match step {
                    PrepareData => m.data = DataDirectory::Secured,
                    CreateService | UpdateService => {
                        assert_eq!(m.data, DataDirectory::Secured);
                        assert_eq!(m.service.is_none(), step == CreateService);
                        let service = m.service.get_or_insert_with(Default::default);
                        service.command = desired.command();
                        service.display_name = desired.display_name.clone();
                        service.auto_start_own_process_as_system = true;
                    }
                    GrantQueryStatus => m.service.as_mut().unwrap().query_status_granted = true,
                    SetFailureActions => m.service.as_mut().unwrap().restart_actions_match = true,
                    SetFailureFlag => m.service.as_mut().unwrap().recover_non_crash = true,
                    SetSas { from, to } => {
                        assert_eq!(m.sas_policy, from);
                        m.sas_policy = to;
                    }
                    RegisterTray => m.tray_command = Some(desired.tray_command()),
                    RemoveTray => m.tray_command = None,
                    StopService => m.service.as_mut().unwrap().state = ServiceState::StopPending,
                    WaitForStop => m.service.as_mut().unwrap().state = ServiceState::Stopped,
                    DeleteService => {
                        assert_eq!(m.service.take().unwrap().state, ServiceState::Stopped);
                    }
                    _ => panic!("unexpected machine step {step:?}"),
                },
                InstallInventory::User(u) => match step {
                    RegisterShell(field) => {
                        if matches!(field, ShellField::Server | ShellField::ThreadingModel) {
                            u.class = true;
                            u.server = true;
                        } else {
                            u.verb = true;
                        }
                        u.fields.insert(field, field.value(desired));
                    }
                    RemoveVerb => {
                        u.verb = false;
                        u.fields.retain(|field, _| {
                            matches!(field, ShellField::Server | ShellField::ThreadingModel)
                        });
                    }
                    RemoveServer => {
                        assert!(!u.verb);
                        u.server = false;
                        u.fields.remove(&ShellField::Server);
                        u.fields.remove(&ShellField::ThreadingModel);
                    }
                    RemoveClass => {
                        assert!(!u.server);
                        u.class = false;
                    }
                    _ => panic!("unexpected user step {step:?}"),
                },
            }
            Ok(())
        }
    }

    // The expected order is supplied by each scenario, not read from the plan.
    // Compare the visible prefix, retry from a new snapshot, then require a no-op.
    fn every_failure(
        desired: &InstallationSpec,
        initial: InstallInventory,
        op: InstallOperation,
        expected: &[InstallStep],
    ) -> InstallInventory {
        let mut clean = Fake::new(initial.clone());
        assert_eq!(
            clean.run(op, desired),
            InstallOutcome::Completed {
                applied: expected.to_vec()
            }
        );
        let retry = if op == Uninstall { Uninstall } else { Repair };
        for (index, &failed) in expected.iter().enumerate() {
            let mut fake = Fake::new(initial.clone());
            fake.faults.push(failed);
            let prefix = &expected[..index];
            let mut visible = Fake::new(initial.clone());
            let mut compensated = Vec::new();
            for &step in prefix {
                if prefix.contains(&CreateService) && step != PrepareData {
                    compensated.push(step);
                } else {
                    visible.apply(step, desired).unwrap();
                }
            }
            compensated.reverse();
            let resume_at = if compensated.is_empty() {
                failed
            } else {
                CreateService
            };
            assert_eq!(
                fake.run(op, desired),
                InstallOutcome::Partial {
                    applied: prefix.to_vec(),
                    compensated,
                    resume_at,
                    cause: format!("{failed:?}: {}", failure(failed)),
                }
            );
            assert_eq!(fake.actual, visible.actual, "after {failed:?}");
            let remaining = retry.plan(desired, &fake.actual);
            assert_eq!(remaining.steps().first(), Some(&resume_at));
            fake.faults.clear();
            assert!(matches!(
                fake.run(retry, desired),
                InstallOutcome::Completed { .. }
            ));
            assert_eq!(fake.actual, clean.actual, "retry after {failed:?}");
            assert!(retry.plan(desired, &fake.actual).steps().is_empty());
        }
        clean.actual
    }

    fn fresh() -> InstallInventory {
        InstallInventory::Machine(MachineInventory::default())
    }

    #[test]
    fn new_and_existing_service_converge_without_destroying_data() {
        let desired = spec();
        let mut steps = [
            PrepareData,
            CreateService,
            GrantQueryStatus,
            SetFailureActions,
            SetFailureFlag,
            ENABLE,
            RegisterTray,
        ];
        let installed = every_failure(&desired, fresh(), Install, &steps);
        let old = InstallInventory::Machine(MachineInventory {
            service: Some(ServiceInventory {
                command: "old binary".into(),
                display_name: "old display name".into(),
                ..Default::default()
            }),
            data: DataDirectory::Existing,
            tray_command: Some("old tray".into()),
            sas_policy: None,
        });
        steps[1] = UpdateService;
        assert_eq!(
            every_failure(&desired, old.clone(), Install, &steps),
            installed
        );
        assert_eq!(every_failure(&desired, old, Repair, &steps), installed);
        let InstallInventory::Machine(machine) = installed else {
            unreachable!()
        };
        let service = machine.service.unwrap();
        assert_eq!(machine.data, DataDirectory::Secured);
        assert!(service.query_status_granted && service.recover_non_crash);
        assert!(service.restart_actions_match && service.auto_start_own_process_as_system);
        assert_eq!(service.display_name, "MioCube Host Service");
        assert_eq!(machine.sas_policy, Some(1));
        assert_eq!(
            machine.tray_command.as_deref(),
            Some(r#""C:\Program Files\MioCube\MioCube-Onboarding.exe" --tray"#)
        );
    }

    #[test]
    fn custom_service_preserves_existing_data_policy_and_default_tray() {
        let desired = InstallationSpec::new(
            ServiceConfig::new(
                Some("MioCubeTest".into()),
                Some(r"C:\Program Files\MioCube Data".into()),
            )
            .unwrap(),
            spec().executable,
        );
        let initial = MachineInventory {
            data: DataDirectory::Existing,
            sas_policy: Some(3),
            tray_command: Some("default tray".into()),
            service: None,
        };
        let installed = every_failure(
            &desired,
            InstallInventory::Machine(initial.clone()),
            Repair,
            &[
                PrepareData,
                CreateService,
                GrantQueryStatus,
                SetFailureActions,
                SetFailureFlag,
            ],
        );
        let InstallInventory::Machine(machine) = &installed else {
            unreachable!()
        };
        let service = machine.service.as_ref().unwrap();
        assert_eq!(service.display_name, "MioCube Host Service (MioCubeTest)");
        assert_eq!(
            service.command,
            r#""C:\Program Files\MioCube\MioCube-Onboarding.exe" --service --service-name MioCubeTest --data-dir "C:\Program Files\MioCube Data""#
        );
        assert_eq!(
            every_failure(&desired, installed, Uninstall, &[DeleteService]),
            InstallInventory::Machine(MachineInventory {
                data: DataDirectory::Secured,
                ..initial
            })
        );
        assert!(
            plan_install(&desired, &InstallInventory::User(UserInventory::default()))
                .steps()
                .is_empty()
        );
    }

    #[test]
    fn late_failure_restores_prior_policy_and_leaves_existing_tray_alone() {
        let desired = spec();
        let initial = InstallInventory::Machine(MachineInventory {
            data: DataDirectory::Existing,
            sas_policy: Some(2),
            tray_command: Some("previous tray".into()),
            service: None,
        });
        every_failure(
            &desired,
            initial,
            Install,
            &[
                PrepareData,
                CreateService,
                GrantQueryStatus,
                SetFailureActions,
                SetFailureFlag,
                SetSas {
                    from: Some(2),
                    to: Some(3),
                },
                RegisterTray,
            ],
        );
    }

    #[test]
    fn repair_preserves_a_running_service_and_only_replaces_the_drifted_flag() {
        let desired = spec();
        let mut fake = Fake::new(fresh());
        fake.run(Install, &desired).into_result().unwrap();
        let mut running = fake.machine().clone();
        let service = running.service.as_mut().unwrap();
        service.state = ServiceState::Active;
        service.recover_non_crash = false;
        let repaired = every_failure(
            &desired,
            InstallInventory::Machine(running.clone()),
            Repair,
            &[SetFailureFlag],
        );
        running.service.as_mut().unwrap().recover_non_crash = true;
        assert_eq!(repaired, InstallInventory::Machine(running));
    }

    #[test]
    fn timeout_waits_for_stop_before_deletion_and_retry_removes_orphan_tray() {
        let desired = spec();
        let mut fake = Fake::new(fresh());
        fake.run(Install, &desired).into_result().unwrap();
        let mut running = fake.machine().clone();
        running.service.as_mut().unwrap().state = ServiceState::Active;
        let removed = every_failure(
            &desired,
            InstallInventory::Machine(running),
            Uninstall,
            &[StopService, WaitForStop, DeleteService, RemoveTray],
        );
        assert_eq!(
            removed,
            InstallInventory::Machine(MachineInventory {
                data: DataDirectory::Secured,
                sas_policy: Some(1),
                ..Default::default()
            })
        );
    }

    #[test]
    fn failed_compensation_reports_only_confirmed_undo_and_can_resume() {
        let desired = spec();
        let undo = SetSas {
            from: Some(1),
            to: None,
        };
        for fault in [undo, DeleteService] {
            let mut fake = Fake::new(fresh());
            fake.faults = vec![RegisterTray, fault];
            let InstallOutcome::Partial {
                compensated,
                resume_at,
                cause,
                ..
            } = fake.run(Install, &desired)
            else {
                panic!("expected partial installation")
            };
            assert!(cause.contains("rollback failed"));
            if fault == undo {
                assert_eq!(
                    compensated,
                    [
                        SetFailureFlag,
                        SetFailureActions,
                        GrantQueryStatus,
                        CreateService
                    ]
                );
                assert_eq!(resume_at, CreateService);
                assert!(fake.machine().service.is_none());
                assert_eq!(fake.machine().sas_policy, Some(1));
            } else {
                assert_eq!(compensated, [ENABLE]);
                assert_eq!(resume_at, ENABLE);
                assert!(fake.machine().service.is_some());
                assert_eq!(fake.machine().sas_policy, None);
            }
            fake.faults.clear();
            fake.run(Repair, &desired).into_result().unwrap();
            let mut clean = Fake::new(fresh());
            clean.run(Install, &desired).into_result().unwrap();
            assert_eq!(fake.actual, clean.actual);
        }
    }

    #[test]
    fn user_registration_cancellation_and_removal_stay_in_the_interactive_scope() {
        use ShellField::*;
        let desired = spec();
        let empty = InstallInventory::User(UserInventory::default());
        let registration = [Server, ThreadingModel, Title, MultiSelect, Handler].map(RegisterShell);
        let installed = every_failure(&desired, empty.clone(), Install, &registration);
        let mut machine = Fake::new(fresh());
        assert!(matches!(
            plan_install(&desired, &empty).execute(&mut machine),
            InstallOutcome::Partial {
                resume_at: Inventory,
                ..
            }
        ));
        assert_eq!(machine.actual, fresh());
        let mut stale = installed.clone();
        let InstallInventory::User(u) = &mut stale else {
            unreachable!()
        };
        assert_eq!(
            u.fields[&ShellField::Server],
            r"C:\Program Files\MioCube\miocube_share_shell.dll"
        );
        for value in u.fields.values_mut() {
            *value = "old".into();
        }
        assert_eq!(
            every_failure(&desired, stale, Repair, &registration),
            installed
        );
        assert_eq!(
            every_failure(
                &desired,
                installed,
                Uninstall,
                &[RemoveVerb, RemoveServer, RemoveClass]
            ),
            empty
        );
    }
}

/// Release-level transaction, separate from the host's idempotent SCM plan.
pub mod release {
    use std::{
        collections::BTreeSet,
        fs,
        io::{self, Error, Result},
        path::Path,
    };

    use serde::{Deserialize, Serialize};
    use sha2::{Digest, Sha256};

    pub const HOST: &str = "MioCube-Onboarding.exe";
    pub const CLI: &str = "miocube.exe";
    pub const MANIFEST: &str = "manifest.json";
    pub const UNINSTALL: &str = "Uninstall.exe";
    const INSTALLER: &str = include_str!("../../packaging/windows/miocube.nsi");

    fn required_payload(script: &str) -> Result<Vec<&str>> {
        let mut files = Vec::new();
        let mut seen = BTreeSet::new();
        let mut bridges = 0;
        let mut ffmpeg = false;
        for line in script.lines().map(str::trim) {
            let Some(declaration) = line.strip_prefix("!insertmacro RequirePayload") else {
                continue;
            };
            let invalid = || Error::other(format!("invalid required payload: {line}"));
            let (role, path) = declaration
                .strip_suffix('"')
                .and_then(|value| value.split_once(" \""))
                .ok_or_else(invalid)?;
            let name = match role {
                " Root" => path,
                " Bridge" | " FFmpeg" => {
                    bridges += usize::from(role == " Bridge");
                    ffmpeg |= role == " FFmpeg";
                    path.strip_prefix("media-runtime/").ok_or_else(invalid)?
                }
                _ => return Err(invalid()),
            };
            let (stem, extension) = name.split_once('.').ok_or_else(invalid)?;
            if stem.is_empty()
                || extension.is_empty()
                || !stem
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
                || !extension.bytes().all(|c| c.is_ascii_alphanumeric())
                || !safe_component(name)
                || !seen.insert(path.to_ascii_lowercase())
            {
                return Err(invalid());
            }
            files.push(path);
        }
        if bridges != 1 || !ffmpeg || !files.contains(&HOST) || !files.contains(&CLI) {
            return Err(Error::other("incomplete Windows payload declarations"));
        }
        Ok(files)
    }

    #[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
    #[serde(deny_unknown_fields)]
    pub struct ReleaseFile {
        pub path: String,
        pub size: u64,
        pub sha256: String,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
    #[serde(deny_unknown_fields)]
    pub struct ReleaseManifest {
        pub version: String,
        pub arch: String,
        pub files: Vec<ReleaseFile>,
    }

    fn version(value: &str) -> Result<[u16; 3]> {
        let mut parts = value.split('.');
        let mut numbers = [0; 3];
        for number in &mut numbers {
            let part = parts.next().unwrap_or_default();
            *number = part.parse().map_err(Error::other)?;
            if number.to_string() != part {
                return Err(Error::other("non-canonical version"));
            }
        }
        if parts.next().is_some() {
            return Err(Error::other("expected major.minor.patch"));
        }
        Ok(numbers)
    }

    pub fn safe_component(part: &str) -> bool {
        let stem = part
            .split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        !part.is_empty()
            && !part.ends_with(['.', ' '])
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_+(). -".contains(&c))
            && !matches!(stem.as_str(), "CON" | "NUL" | "PRN" | "AUX")
            && !(stem.len() == 4
                && stem.as_bytes()[3].is_ascii_digit()
                && (stem.starts_with("COM") || stem.starts_with("LPT")))
    }

    pub fn reject_link(path: &Path) -> Result<fs::Metadata> {
        let metadata = fs::symlink_metadata(path)?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 {
                return Err(Error::other(format!("reparse point: {}", path.display())));
            }
        }
        if !metadata.is_file() && !metadata.is_dir() {
            return Err(Error::other(format!(
                "not a regular object: {}",
                path.display()
            )));
        }
        Ok(metadata)
    }

    pub fn digest(path: &Path) -> Result<String> {
        let mut hash = Sha256::new();
        io::copy(&mut fs::File::open(path)?, &mut hash)?;
        Ok(format!("{:x}", hash.finalize()))
    }

    impl ReleaseManifest {
        pub fn read(root: &Path) -> Result<Self> {
            reject_link(root)?;
            let file = root.join(MANIFEST);
            reject_link(&file)?;
            let manifest: Self = serde_json::from_slice(&fs::read(file)?)?;
            manifest.validate()?;
            Ok(manifest)
        }

        pub fn validate(&self) -> Result<()> {
            version(&self.version)?;
            if self.arch != "x64" {
                return Err(Error::other("expected x64 package"));
            }
            let required = required_payload(INSTALLER)?;
            let mut seen = BTreeSet::new();
            for entry in &self.files {
                let name = entry.path.as_str();
                if !(required.contains(&name) || name.starts_with("media-runtime/"))
                    || !name.split('/').all(safe_component)
                    || !seen.insert(name.to_ascii_lowercase())
                    || entry.size == 0
                    || entry.sha256.len() != 64
                    || !entry
                        .sha256
                        .bytes()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
                {
                    return Err(Error::other(format!("invalid manifest entry: {name}")));
                }
            }
            for name in required {
                if !self.files.iter().any(|entry| entry.path == name) {
                    return Err(Error::other(format!("required file missing: {name}")));
                }
            }
            Ok(())
        }

        /// A repair may replace missing or damaged files, but never adopt
        /// unrelated files. Walk the actual tree before opening nested paths.
        pub fn inventory(&self, root: &Path, installed: bool) -> Result<Vec<ReleaseFile>> {
            self.validate()?;
            inventory_tree(root, |name, directory| {
                self.owns(name, directory, installed)
            })
        }

        fn require_intact_host(&self, inventory: &[ReleaseFile]) -> Result<()> {
            if self
                .files
                .iter()
                .any(|entry| entry.path == HOST && inventory.contains(entry))
            {
                Ok(())
            } else {
                Err(Error::other(
                    "installed service host failed integrity check",
                ))
            }
        }

        fn owns(&self, name: &str, directory: bool, installed: bool) -> bool {
            if directory {
                self.files
                    .iter()
                    .any(|e| e.path.starts_with(&format!("{name}/")))
            } else {
                name == MANIFEST
                    || (installed && name == UNINSTALL)
                    || self.files.iter().any(|e| e.path == name)
            }
        }

        /// A staged or partially discarded release may be incomplete or
        /// locked. Check every name without opening files for hashing.
        pub fn check_partial(&self, root: &Path) -> Result<()> {
            self.validate()?;
            walk_tree(
                root,
                |name, directory| self.owns(name, directory, true),
                |_, _| Ok(()),
            )
        }

        pub fn verify(&self, root: &Path, installed: bool) -> Result<()> {
            let files = self.inventory(root, installed)?;
            if self != &Self::read(root)?
                || !self.files.iter().all(|entry| files.contains(entry))
                || (installed
                    && !files
                        .iter()
                        .any(|entry| entry.path == UNINSTALL && entry.size > 0))
            {
                return Err(Error::other("release inventory or SHA-256 mismatch"));
            }
            Ok(())
        }
    }

    fn inventory_tree(
        root: &Path,
        allowed: impl Fn(&str, bool) -> bool,
    ) -> Result<Vec<ReleaseFile>> {
        let mut files = Vec::new();
        walk_tree(root, allowed, |name, size| {
            files.push(ReleaseFile {
                sha256: digest(&root.join(&name))?,
                path: name,
                size,
            });
            Ok(())
        })?;
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    }

    fn walk_tree(
        root: &Path,
        allowed: impl Fn(&str, bool) -> bool,
        mut file: impl FnMut(String, u64) -> Result<()>,
    ) -> Result<()> {
        reject_link(root)?;
        let mut pending = vec![root.to_owned()];
        while let Some(dir) = pending.pop() {
            for item in fs::read_dir(dir)? {
                let path = item?.path();
                let metadata = reject_link(&path)?;
                let name = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                if metadata.is_dir() && allowed(&name, true) {
                    pending.push(path);
                } else if metadata.is_file() && allowed(&name, false) {
                    file(name, metadata.len())?;
                } else {
                    return Err(Error::other(format!("unmanaged release object: {name}")));
                }
            }
        }
        Ok(())
    }

    fn pre_nsis_file(name: &str, directory: bool) -> bool {
        if directory {
            name == "media-runtime"
        } else {
            required_payload(INSTALLER).is_ok_and(|files| files.contains(&name))
                || matches!(
                    name,
                    ".wintun-owner.json"
                        | "miocube-wintun.owner"
                        | "media-runtime/FFmpeg-LICENSE.txt"
                        | "media-runtime/MioCube-bridge-LICENSE-MIT.txt"
                        | "media-runtime/ffmpeg-receipt.json"
                )
        }
    }

    /// Only a new apply with an independently verified SCM registration may
    /// adopt a manifestless deployment. Never manufacture a version or manifest
    /// for the backup: rollback must return precisely the original tree.
    #[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
    pub enum InstalledRelease {
        Managed(ReleaseManifest),
        PreNsis,
    }

    impl InstalledRelease {
        pub fn inspect(root: &Path, allow_adoption: bool) -> Result<(Self, Vec<ReleaseFile>)> {
            reject_link(root)?;
            let previous = match reject_link(&root.join(MANIFEST)) {
                Ok(_) => Self::Managed(ReleaseManifest::read(root)?),
                Err(e) if e.kind() == io::ErrorKind::NotFound && allow_adoption => Self::PreNsis,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    return Err(Error::other(
                        "missing manifest and no verified pre-NSIS service",
                    ));
                }
                Err(e) => return Err(e),
            };
            let files = previous.inventory(root)?;
            Ok((previous, files))
        }

        pub fn validate_snapshot(&self, files: &[ReleaseFile]) -> Result<()> {
            match self {
                Self::Managed(manifest) => {
                    manifest.validate()?;
                    if !files.iter().any(|f| f.path == MANIFEST)
                        || files.iter().any(|f| !manifest.owns(&f.path, false, true))
                    {
                        return Err(Error::other("invalid managed backup inventory"));
                    }
                }
                Self::PreNsis => {
                    if files.iter().any(|f| !pre_nsis_file(&f.path, false)) {
                        return Err(Error::other("invalid pre-NSIS backup inventory"));
                    }
                    for required in [HOST, CLI, "wintun.dll"] {
                        if !files.iter().any(|f| f.path == required && f.size > 0) {
                            return Err(Error::other(format!(
                                "incomplete pre-NSIS installation: {required}"
                            )));
                        }
                    }
                }
            }
            Ok(())
        }

        pub fn check_partial(&self, root: &Path, files: &[ReleaseFile]) -> Result<()> {
            walk_tree(
                root,
                |name, directory| {
                    if directory {
                        match self {
                            Self::Managed(manifest) => manifest.owns(name, true, true),
                            Self::PreNsis => pre_nsis_file(name, true),
                        }
                    } else {
                        files.iter().any(|f| f.path == name)
                    }
                },
                |_, _| Ok(()),
            )
        }

        pub fn version(&self) -> Option<&str> {
            match self {
                Self::Managed(manifest) => Some(&manifest.version),
                Self::PreNsis => None,
            }
        }

        /// Given a verified ownership inventory, require the previous host
        /// to match its manifest whenever the transaction can execute it.
        /// A stopped same-version repair restores its prior registration
        /// directly through SCM, so its original damaged tree can be kept
        /// stopped on rollback without executing that tree.
        pub fn validate_host_for_transaction(
            &self,
            inventory: &[ReleaseFile],
            incoming: Option<&ReleaseManifest>,
            service: Option<super::ServiceState>,
        ) -> Result<()> {
            let Self::Managed(previous) = self else {
                // Adoption already requires a complete pre-NSIS inventory.
                return Ok(());
            };
            let Some(incoming) = incoming else {
                return previous.require_intact_host(inventory);
            };
            match service {
                None => Ok(()),
                Some(super::ServiceState::Stopped) if incoming.version == previous.version => {
                    Ok(())
                }
                Some(_) => previous.require_intact_host(inventory),
            }
        }

        pub fn inventory(&self, root: &Path) -> Result<Vec<ReleaseFile>> {
            match self {
                Self::Managed(manifest) => manifest.inventory(root, true),
                Self::PreNsis => {
                    let files = inventory_tree(root, pre_nsis_file)?;
                    self.validate_snapshot(&files)?;
                    Ok(files)
                }
            }
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    pub enum InstallMode {
        FreshInstall,
        Upgrade { from_version: String },
        RepairSameVersion,
        ReinstallKeepingData,
        BlockedDowngrade,
        BlockedUntrustedPath,
    }

    pub fn install_mode(
        old: Option<&str>,
        new: &str,
        data_exists: bool,
        trusted: bool,
        allow_downgrade: bool,
    ) -> Result<InstallMode> {
        use InstallMode::*;
        let target = version(new)?;
        Ok(match old {
            _ if !trusted => BlockedUntrustedPath,
            None if data_exists => ReinstallKeepingData,
            None => FreshInstall,
            Some(from) if version(from)? == target => RepairSameVersion,
            Some(from) if version(from)? > target && !allow_downgrade => BlockedDowngrade,
            Some(from) => Upgrade {
                from_version: from.into(),
            },
        })
    }

    use miocube_types::host_ipc::{
        LocalApiHostMode, LocalApiNodeIdentity, LocalApiResponse, LocalApiStage,
    };

    /// A Down reply proves the host is responsive, not that it has no identity.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct ServiceObservation {
        pub identity: LocalApiNodeIdentity,
        pub down: bool,
    }

    pub fn observe_status(exit: i32, status: &serde_json::Value) -> Result<ServiceObservation> {
        let LocalApiResponse::Status { snapshot } = serde_json::from_value(status.clone())? else {
            return Err(Error::other("expected status from service"));
        };
        let identity = snapshot
            .configuration_identity()
            .map_err(|code| Error::other(format!("cannot verify node identity: {code:?}")))?;
        let expected = if identity == LocalApiNodeIdentity::Unconfigured {
            3
        } else {
            0
        };
        if snapshot.host_mode != LocalApiHostMode::WindowsService || exit != expected {
            return Err(Error::other("service mode or CLI exit code mismatch"));
        }
        Ok(ServiceObservation {
            identity,
            down: snapshot.stage == LocalApiStage::Down,
        })
    }

    impl ServiceObservation {
        /// Before Switch compare against a controlled, stopped profile. Down
        /// without a live ID must resolve to an actual configured node.
        pub fn verify_offline(self, saved: Option<&str>) -> Result<()> {
            let matches = match self.identity {
                LocalApiNodeIdentity::Unconfigured => saved.is_none(),
                LocalApiNodeIdentity::Configured(id) => saved == Some(id.to_string().as_str()),
                LocalApiNodeIdentity::RequiresOfflineRead => {
                    saved.is_some_and(|id| id.parse::<miocube_types::NodeId>().is_ok())
                }
            };
            if matches {
                Ok(())
            } else {
                Err(Error::other("configured node ID mismatch"))
            }
        }
    }

    pub fn verify_status(exit: i32, status: &serde_json::Value, node: Option<&str>) -> bool {
        observe_status(exit, status).is_ok_and(|observed| {
            observed.identity != LocalApiNodeIdentity::RequiresOfflineRead
                && observed.verify_offline(node).is_ok()
        })
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
    pub enum Phase {
        Staging,
        Applying,
        Verified,
        Committed,
        Rollback,
        RecoveryNeeded,
        Cleaning,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum Step {
        Stage,
        Stop,
        Switch,
        Register,
        Health,
        Integrate,
        Commit,
        Restore,
        Cleanup,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub enum FileRollback {
        KeepOriginal,
        RemoveNew,
        RestoreBackup { discard_new: bool },
    }

    /// Same-volume renames make presence of the backup authoritative, even
    /// when power was lost between moving the old tree and publishing the new.
    pub fn file_rollback(had_target: bool, backup: bool, target: bool) -> Result<FileRollback> {
        use FileRollback::*;
        match (had_target, backup, target) {
            (true, true, discard_new) => Ok(RestoreBackup { discard_new }),
            (false, false, true) => Ok(RemoveNew),
            (true, false, true) | (false, false, false) => Ok(KeepOriginal),
            _ => Err(Error::other("inconsistent rollback inventory")),
        }
    }

    /// The caller persists the next phase before performing its side effects.
    /// A step is also the injection boundary for I/O failures or power loss.
    impl Phase {
        pub fn next(self, step: Step) -> Result<Self> {
            use Phase::*;
            use Step::*;
            match (self, step) {
                (Staging, Stage) => Ok(Applying),
                (Applying, Stop | Switch | Register | Health) => Ok(Applying),
                (Applying, Integrate) => Ok(Verified),
                (Verified, Commit) => Ok(Committed),
                (Applying | Rollback | RecoveryNeeded, Restore) => Ok(Rollback),
                (Staging | Committed | Rollback | Cleaning, Cleanup) => Ok(Cleaning),
                _ => Err(Error::other("invalid installer transition")),
            }
        }

        pub fn recovery(self) -> Step {
            match self {
                Self::Staging | Self::Committed | Self::Cleaning => Step::Cleanup,
                Self::Verified => Step::Commit,
                Self::Applying | Self::Rollback | Self::RecoveryNeeded => Step::Restore,
            }
        }

        pub fn may_purge(self, uninstall: bool, requested: bool, owned: bool) -> bool {
            self == Self::Committed && uninstall && requested && owned
        }
    }

    /// The live namespace contains only the journal. Nothing in that reusable
    /// directory may ever be scheduled for deletion at reboot.
    pub const JOURNAL: &str = "transaction.json";
    pub const JOURNAL_TEMP: &str = "transaction.tmp";

    #[derive(Debug, Eq, PartialEq)]
    pub enum JournalLayout {
        Absent,
        Empty,
        Temporary,
        Published,
    }

    pub fn journal_layout(root: &Path) -> Result<JournalLayout> {
        match reject_link(root) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(JournalLayout::Absent),
            Err(e) => return Err(e),
            Ok(meta) if !meta.is_dir() => {
                return Err(Error::other("invalid transaction directory"));
            }
            Ok(_) => (),
        }
        let mut layout = JournalLayout::Empty;
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            if !reject_link(&entry.path())?.is_file() {
                return Err(Error::other("unexpected transaction directory entry"));
            }
            match entry.file_name().to_str() {
                Some(JOURNAL) => layout = JournalLayout::Published,
                Some(JOURNAL_TEMP) if layout != JournalLayout::Published => {
                    layout = JournalLayout::Temporary
                }
                Some(JOURNAL_TEMP) => (),
                _ => {
                    return Err(Error::other(
                        "unknown transaction object; retained for inspection",
                    ));
                }
            }
        }
        Ok(layout)
    }

    #[cfg(windows)]
    pub fn read_transaction_file(path: &Path) -> Result<fs::File> {
        super::super::machine_data::read_transaction_file(path)
    }

    #[cfg(windows)]
    pub fn pin_transaction_directory(path: &Path) -> Result<fs::File> {
        super::super::machine_data::pin_transaction_directory(path)
    }

    #[cfg(windows)]
    pub fn transaction_id() -> String {
        format!("{:032x}", rand::random::<u128>())
    }

    #[cfg(windows)]
    pub fn create_transaction_directory(path: &Path) -> Result<()> {
        super::super::create_protected_directory(path).map(drop)
    }

    #[cfg(windows)]
    pub fn create_transaction_file(path: &Path) -> Result<fs::File> {
        super::super::create_protected_file(path)
    }

    #[cfg(windows)]
    pub fn publish(from: &Path, to: &Path, replace: bool) -> Result<()> {
        crate::native_files::move_windows(from, to, replace)
    }

    #[cfg(windows)]
    pub fn pin_machine_profile(data: &Path) -> Result<impl Drop> {
        let config = super::ServiceConfig::new(None, Some(data.into())).map_err(Error::other)?;
        super::super::machine_data::pin_offline_profile(&config).map_err(Error::other)
    }

    /// Record this before committing an explicit uninstall. Re-probing after
    /// a partial purge could mistake unrelated profile files for a flat node.
    #[derive(Debug, Copy, Clone, Serialize, Deserialize, Eq, PartialEq)]
    pub enum NodeRoot {
        Flat,
        Nested,
    }

    #[cfg(windows)]
    pub fn machine_node_root(data: &Path) -> Result<Option<NodeRoot>> {
        use crate::local_api::{NodeDirectory, resolve_node_directory};
        if !data.try_exists()? {
            return Ok(None);
        }
        let _guard = pin_machine_profile(data)?;
        Ok(match resolve_node_directory(data)? {
            NodeDirectory::Fresh { .. } => None,
            NodeDirectory::Existing { node_dir } if node_dir == data => Some(NodeRoot::Flat),
            NodeDirectory::Existing { .. } => Some(NodeRoot::Nested),
        })
    }

    /// The stopped profile's identity locations, recorded before uninstall
    /// commits. The journal stores selectors, never paths that can be redirected
    /// to another profile. Recovery replays this scope after keys are gone.
    #[cfg(any(windows, test))]
    #[derive(Debug, Copy, Clone, Serialize, Deserialize, Eq, PartialEq)]
    #[serde(deny_unknown_fields)]
    pub struct NodePurgeScope {
        root: Option<NodeRoot>,
        migration_target: bool,
    }

    #[cfg(any(windows, test))]
    impl NodePurgeScope {
        /// Call after stopping the service and before committing an explicit
        /// identity purge. A migration child must belong to this node.
        #[cfg(windows)]
        pub fn capture(data: &Path) -> Result<Self> {
            if !present_directory(data)? {
                return Ok(Self {
                    root: None,
                    migration_target: false,
                });
            }
            let _guard = pin_machine_profile(data)?;
            Self::capture_pinned(data)
        }

        fn capture_pinned(data: &Path) -> Result<Self> {
            use crate::local_api::{NodeDirectory, resolve_node_directory};
            let root = match resolve_node_directory(data)? {
                NodeDirectory::Fresh { .. } => None,
                NodeDirectory::Existing { node_dir } if node_dir == data => Some(NodeRoot::Flat),
                NodeDirectory::Existing { .. } => Some(NodeRoot::Nested),
            };
            let mut scope = Self {
                root,
                migration_target: false,
            };
            if let Some(source) = scope.node_dir(data) {
                scope.migration_target =
                    crate::network_migration::migration_target_for_identity_purge(&source)
                        .map_err(Error::other)?
                        .is_some();
            }
            Ok(scope)
        }

        fn node_dir(self, data: &Path) -> Option<std::path::PathBuf> {
            match self.root? {
                NodeRoot::Flat => Some(data.to_owned()),
                NodeRoot::Nested => Some(data.join("node")),
            }
        }

        /// Replay only after the uninstall is committed and SCM is absent.
        /// The recognized target is purged first; foreign children are kept.
        #[cfg(windows)]
        pub fn purge(self, data: &Path) -> Result<()> {
            if !present_directory(data)? {
                return Ok(());
            }
            {
                let _guard = pin_machine_profile(data)?;
                self.purge_pinned(data)?;
            }
            remove_empty(&data.join("logs"))?;
            remove_empty(&data.join("cli-staging"))?;
            remove_empty(data)
        }

        fn purge_pinned(self, data: &Path) -> Result<()> {
            use crate::{
                local_api::{NodeDirectory, resolve_node_directory},
                network_migration::target_directory,
            };
            match self.node_dir(data) {
                Some(source) if present_directory(&source)? => {
                    let target = target_directory(&source);
                    if present_directory(&target)? {
                        if !self.migration_target {
                            return Err(Error::other("migration target not recorded for purge"));
                        }
                        purge_node_records(&target)?;
                        fs::remove_dir(&target).map_err(|error| {
                            Error::new(
                                error.kind(),
                                format!(
                                    "could not remove migration target '{}': {error}",
                                    target.display()
                                ),
                            )
                        })?;
                    }
                    purge_node_records(&source)?;
                }
                None if self.migration_target => {
                    return Err(Error::other("invalid migration purge scope"));
                }
                _ => {}
            }
            let canonical_node = data.join("node");
            remove_empty(&canonical_node)?;
            // Fresh probes by marker, but publishing a new node also needs
            // the canonical creation path to be absent.
            if present_directory(&canonical_node)? {
                return Err(Error::other(
                    "unrecognized contents block creation of a new node",
                ));
            }
            if !matches!(resolve_node_directory(data)?, NodeDirectory::Fresh { .. }) {
                return Err(Error::other(
                    "unrecognized node state remains after identity purge",
                ));
            }

            for name in [
                "node.host-lock",
                "service-config.json",
                "localapi-operator.json",
                "desktop-stream-display-restore.json",
                "audio_mute_restore.json",
                "receive-dir.json",
                super::super::WINTUN_OWNER,
            ] {
                remove_regular(&data.join(name))?;
            }
            let logs = data.join("logs");
            if present_directory(&logs)? {
                for entry in fs::read_dir(logs)? {
                    let entry = entry?;
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if name.ends_with(".log")
                        && (name.starts_with("service-runtime-") || name.starts_with("link-"))
                    {
                        remove_regular(&entry.path())?;
                    }
                }
            }
            Ok(())
        }
    }

    #[cfg(any(windows, test))]
    fn purge_node_records(root: &Path) -> Result<()> {
        use crate::native_network::NodeFileKind;

        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == "service.paused"
                || NodeFileKind::classify(&name).is_some_and(NodeFileKind::purge)
            {
                remove_regular(&entry.path())?;
            }
        }
        let tasks = root.join("file-tasks-v1");
        if present_directory(&tasks)? {
            for entry in fs::read_dir(&tasks)? {
                let path = entry?.path();
                if matches!(
                    path.extension().and_then(|v| v.to_str()),
                    Some("json" | "sent")
                ) && path
                    .file_stem()
                    .and_then(|v| v.to_str())
                    .is_some_and(|id| id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit()))
                {
                    remove_regular(&path)?;
                }
            }
            remove_empty(&tasks)?;
        }
        Ok(())
    }

    #[cfg(any(windows, test))]
    fn present_directory(path: &Path) -> Result<bool> {
        match reject_link(path) {
            Ok(meta) if meta.is_dir() => Ok(true),
            Ok(_) => Err(Error::other(format!(
                "not an identity directory: {}",
                path.display()
            ))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    #[cfg(any(windows, test))]
    fn remove_regular(path: &Path) -> Result<()> {
        match reject_link(path) {
            Ok(meta) if meta.is_file() => fs::remove_file(path),
            Ok(_) => Err(Error::other(format!(
                "not an identity file: {}",
                path.display()
            ))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    #[cfg(any(windows, test))]
    fn remove_empty(path: &Path) -> Result<()> {
        if present_directory(path)? && fs::read_dir(path)?.next().is_none() {
            fs::remove_dir(path)?;
        }
        Ok(())
    }

    /// Persistent service intent, separate from replacement/retirement state.
    /// The caller holds the node lease or has stopped and pinned the profile.
    pub fn node_paused(node_dir: &Path) -> Result<bool> {
        match fs::symlink_metadata(node_dir.join("service.paused")) {
            Ok(meta) if meta.is_file() => Ok(true),
            Ok(_) => Err(Error::other("invalid service pause marker")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn set_node_paused(node_dir: &Path, paused: bool) -> Result<()> {
        if node_paused(node_dir)? == paused {
            return Ok(());
        }
        let marker = node_dir.join("service.paused");
        if paused {
            crate::native_files::write_private_new_atomic(&marker, b"down\n")
        } else {
            fs::remove_file(marker)?;
            crate::native_files::sync_directory(node_dir)
        }
    }

    /// Return only the public ID. Never pass key material to the installer.
    #[cfg(windows)]
    pub fn offline_node_id(data: &Path) -> Result<Option<String>> {
        use crate::local_api::{NodeDirectory, resolve_node_directory};
        use crate::native_network::CredentialFile;
        use miocube_types::NodeId;
        use p2panda_core::SigningKey;

        if !data.try_exists()? {
            return Ok(None);
        }
        let _guard = pin_machine_profile(data)?;
        let NodeDirectory::Existing { node_dir } = resolve_node_directory(data)? else {
            return Ok(None);
        };
        if node_dir
            .join(crate::native_node_replacement::RETIRED)
            .try_exists()?
        {
            // A verified retirement retains both retry markers, not a live key.
            crate::native_node_replacement::replacement_paused(&node_dir)
                .map_err(|e| Error::other(e.to_string()))?;
            return Ok(None);
        }
        if !node_dir.join("management.sqlite").is_file()
            || fs::metadata(node_dir.join("network.anchor"))?.len() != 64
        {
            return Err(Error::other("incomplete offline node state"));
        }
        let key = CredentialFile::NodeKey
            .read(&node_dir)
            .map_err(|e| Error::other(e.to_string()))?;
        let public = SigningKey::from_bytes(&*key).verifying_key();
        Ok(Some(NodeId::from_bytes(*public.as_bytes()).to_string()))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn modes_compare_numbers_not_strings() {
            use InstallMode::*;
            let mode =
                |old, data, trusted| install_mode(old, "1.10.0", data, trusted, false).unwrap();
            assert_eq!(mode(None, false, true), FreshInstall);
            assert_eq!(mode(None, true, true), ReinstallKeepingData);
            assert_eq!(mode(Some("1.10.0"), true, true), RepairSameVersion);
            assert_eq!(mode(Some("1.11.0"), true, true), BlockedDowngrade);
            assert_eq!(mode(Some("1.9.9"), true, false), BlockedUntrustedPath);
            assert_eq!(
                mode(Some("1.9.9"), true, true),
                Upgrade {
                    from_version: "1.9.9".into()
                }
            );
            assert!(install_mode(None, "1.02.3", false, true, false).is_err());
        }

        #[test]
        fn every_crash_boundary_and_purge_policy() {
            use Phase::*;
            use Step::*;
            let mut phase = Staging;
            assert_eq!(phase.recovery(), Cleanup);
            for step in [Stage, Stop, Switch, Register, Health, Integrate, Commit] {
                phase = phase.next(step).unwrap();
                let saved: Phase =
                    serde_json::from_str(&serde_json::to_string(&phase).unwrap()).unwrap();
                match step {
                    Integrate => assert_eq!(saved.recovery(), Commit),
                    Commit => assert_eq!(saved.recovery(), Cleanup),
                    _ => {
                        assert_eq!(saved.recovery(), Restore);
                        let undo = saved.next(Restore).unwrap();
                        assert_eq!(undo.recovery(), Restore);
                        assert_eq!(RecoveryNeeded.next(Restore).unwrap(), Rollback);
                    }
                }
                assert_eq!(phase.may_purge(true, true, true), phase == Committed);
                assert!(!phase.may_purge(true, false, true));
                assert!(!phase.may_purge(true, true, false));
                assert!(!phase.may_purge(false, true, true));
            }
            for phase in [Staging, Rollback, Committed, Cleaning] {
                let retired = phase.next(Cleanup).unwrap();
                assert_eq!(retired, Cleaning);
                assert_eq!(retired.recovery(), Cleanup);
                assert!(!retired.may_purge(true, true, true));
                assert!(retired.next(Restore).is_err());
            }
            assert!(Applying.next(Cleanup).is_err());
            assert!(Staging.next(Commit).is_err());
            assert!(Committed.next(Restore).is_err());
        }

        #[test]
        fn rollback_is_replayable_at_both_directory_renames() {
            use FileRollback::*;
            assert_eq!(file_rollback(true, false, true).unwrap(), KeepOriginal);
            assert_eq!(
                file_rollback(true, true, false).unwrap(),
                RestoreBackup { discard_new: false }
            );
            assert_eq!(
                file_rollback(true, true, true).unwrap(),
                RestoreBackup { discard_new: true }
            );
            assert_eq!(file_rollback(false, false, true).unwrap(), RemoveNew);
            assert_eq!(file_rollback(false, false, false).unwrap(), KeepOriginal);
            assert!(file_rollback(true, false, false).is_err());
            assert!(file_rollback(false, true, true).is_err());
        }

        #[test]
        fn unconfigured_is_not_a_healthy_upgrade() {
            use miocube_types::host_ipc::{LocalApiAccessTier, LocalApiStatusDto};

            let id = miocube_types::NodeId::from_bytes([7; 32]).to_string();
            let mut status = serde_json::to_value(LocalApiResponse::Status {
                snapshot: LocalApiStatusDto {
                    stage: LocalApiStage::Unconfigured,
                    run_id: None,
                    guest_phase: None,
                    node_id: None,
                    network_id: None,
                    host_mode: LocalApiHostMode::WindowsService,
                    access_tier: LocalApiAccessTier::Admin,
                    operator: None,
                    display_name: None,
                    has_device_alias: false,
                    active_services: vec![],
                    notifications: Default::default(),
                    port_mapping: None,
                    pending_actions: vec![],
                },
            })
            .unwrap();
            assert!(verify_status(3, &status, None));
            assert!(!verify_status(3, &status, Some(&id)));
            status["snapshot"]["stage"] = "down".into();
            let paused = observe_status(0, &status).unwrap();
            assert!(paused.down);
            assert!(paused.verify_offline(None).is_err());
            paused.verify_offline(Some(&id)).unwrap();
            assert!(!verify_status(0, &status, None));
            assert!(!verify_status(0, &status, Some(&id)));
            status["snapshot"]["node_id"] = id.clone().into();
            assert!(verify_status(0, &status, Some(&id)));
            status["snapshot"]["stage"] = "starting".into();
            assert!(observe_status(0, &status).is_err());
            status["snapshot"]["stage"] = "running".into();
            assert!(verify_status(0, &status, Some(&id)));
            assert!(!verify_status(0, &status, Some("different")));
            status["snapshot"]["host_mode"] = "standalone".into();
            assert!(!verify_status(0, &status, Some(&id)));
        }

        #[test]
        fn paused_intent_survives_reopen_until_explicit_up() {
            let profile = tempfile::tempdir().unwrap();
            let root = profile.path();
            assert!(!node_paused(root).unwrap());
            set_node_paused(root, true).unwrap();
            set_node_paused(root, true).unwrap();
            assert!(node_paused(root).unwrap());
            set_node_paused(root, false).unwrap();
            assert!(!node_paused(root).unwrap());
        }

        #[test]
        fn reject_invalid_installer_declarations() {
            for bad in [
                "Root \"../escape.exe\"",
                "Bridge \"media-runtime/second.dll\"",
                "Root \"MIOCUBE.exe\"",
            ] {
                assert!(
                    required_payload(&format!("{INSTALLER}\n!insertmacro RequirePayload {bad}"))
                        .is_err()
                );
            }
            assert!(
                required_payload(
                    &INSTALLER.replace("RequirePayload Bridge", "RequirePayload FFmpeg")
                )
                .is_err()
            );
        }

        #[test]
        fn journal_layout_distinguishes_interrupted_writes_from_unknown_state() {
            use JournalLayout::*;
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("bootstrap");
            assert_eq!(journal_layout(&root).unwrap(), Absent);
            fs::create_dir(&root).unwrap();
            assert_eq!(journal_layout(&root).unwrap(), Empty);
            fs::write(root.join(JOURNAL_TEMP), b"{").unwrap();
            assert_eq!(journal_layout(&root).unwrap(), Temporary);
            fs::write(root.join(JOURNAL), b"published").unwrap();
            assert_eq!(journal_layout(&root).unwrap(), Published);
            fs::write(root.join("private"), b"keep").unwrap();
            assert!(journal_layout(&root).is_err());
            assert_eq!(fs::read(root.join("private")).unwrap(), b"keep");
            fs::remove_file(root.join("private")).unwrap();
            fs::remove_file(root.join(JOURNAL)).unwrap();
            fs::create_dir(root.join(JOURNAL)).unwrap();
            assert!(journal_layout(&root).is_err());
        }

        #[test]
        fn adoption_requires_verified_service_complete_core_and_no_foreign_entries() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            for name in [HOST, CLI] {
                fs::write(root.join(name), b"old").unwrap();
            }
            assert!(InstalledRelease::inspect(root, true).is_err());
            fs::write(root.join("wintun.dll"), b"dll").unwrap();
            assert!(InstalledRelease::inspect(root, false).is_err());
            assert_eq!(
                InstalledRelease::inspect(root, true).unwrap().0,
                InstalledRelease::PreNsis
            );
            fs::create_dir(root.join("media-runtime")).unwrap();
            for foreign in [
                "notes.txt",
                "media-runtime/photo.jpg",
                "miocube-wintun.owner.bak",
                UNINSTALL,
                MANIFEST,
            ] {
                fs::write(root.join(foreign), b"foreign").unwrap();
                assert!(InstalledRelease::inspect(root, true).is_err(), "{foreign}");
                assert_eq!(fs::read(root.join(foreign)).unwrap(), b"foreign");
                fs::remove_file(root.join(foreign)).unwrap();
            }
        }

        #[tokio::test]
        async fn migration_identity_purge_keeps_other_files_and_replays_the_saved_scope() {
            use crate::{
                local_api::{NodeDirectory, resolve_node_directory},
                manual_admission::ManualInvitation,
                native_network::NativeNetwork,
                network_migration::{
                    confirm_client_invitation, mark_switched, mark_target_validated,
                    target_directory,
                },
            };

            let temp = tempfile::tempdir().unwrap();
            let issuer = crate::native_pairing::test_delivery::issuer(&temp.path().join("issuer"))
                .await
                .unwrap();
            let invitation = issuer.invitation().await.unwrap();
            let material = ManualInvitation::decode(&invitation.material_bytes().unwrap()).unwrap();
            for nested in [false, true] {
                let profile = temp.path().join(if nested { "nested" } else { "flat" });
                if nested {
                    fs::create_dir(&profile).unwrap();
                }
                let source = if nested {
                    profile.join("node")
                } else {
                    profile.clone()
                };
                let original = NativeNetwork::create(&source).await.unwrap();
                let node_id = original.status().node_id;
                let target = target_directory(&source);
                let migrated = NativeNetwork::join_migration(&target, material, &original.node_key)
                    .await
                    .unwrap();
                assert_eq!(migrated.status().node_id, node_id);
                migrated.close().await;
                original.close().await;
                confirm_client_invitation(&source, &invitation).unwrap();
                mark_target_validated(&source).unwrap();
                mark_switched(&source).unwrap();
                assert_eq!(
                    crate::native_migration::active_node_directory(&source).unwrap(),
                    target
                );

                fs::create_dir(profile.join("received")).unwrap();
                fs::write(profile.join("received/item"), b"keep received file").unwrap();
                fs::write(profile.join("backup.miocube"), b"keep backup").unwrap();
                let scope = NodePurgeScope::capture_pinned(&profile).unwrap();
                assert_eq!(
                    scope.root,
                    Some(if nested {
                        NodeRoot::Nested
                    } else {
                        NodeRoot::Flat
                    })
                );
                assert!(scope.migration_target);
                let journal = serde_json::to_string(&scope).unwrap();

                // Interrupt after a target write. Its keys can no longer be
                // used to reclassify the journal's ownership scope on recovery.
                fs::remove_file(target.join("node.key")).unwrap();
                let recovered: NodePurgeScope = serde_json::from_str(&journal).unwrap();
                assert!(NodePurgeScope::capture_pinned(&profile).is_err());
                recovered.purge_pinned(&profile).unwrap();
                recovered.purge_pinned(&profile).unwrap();
                assert!(!target.exists());
                let NodeDirectory::Fresh { node_dir } = resolve_node_directory(&profile).unwrap()
                else {
                    panic!("migration still blocks onboarding");
                };
                assert_eq!(
                    fs::read(profile.join("received/item")).unwrap(),
                    b"keep received file"
                );
                assert_eq!(
                    fs::read(profile.join("backup.miocube")).unwrap(),
                    b"keep backup"
                );
                let fresh = NativeNetwork::create(node_dir).await.unwrap();
                assert_ne!(fresh.status().node_id, node_id);
                fresh.close().await;
            }
            issuer.close().await.unwrap();
        }

        fn install_fixture(root: &Path) -> ReleaseManifest {
            fs::create_dir_all(root.join("media-runtime/licenses")).unwrap();
            let nested = "media-runtime/licenses/notice.txt";
            let mut manifest = ReleaseManifest {
                version: "1.0.0".into(),
                arch: "x64".into(),
                files: Vec::new(),
            };
            for name in required_payload(INSTALLER)
                .unwrap()
                .into_iter()
                .chain([nested])
            {
                fs::write(root.join(name), b"abc").unwrap();
                manifest.files.push(ReleaseFile {
                    path: name.into(),
                    size: 3,
                    sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
                        .into(),
                });
            }
            fs::write(root.join(MANIFEST), serde_json::to_vec(&manifest).unwrap()).unwrap();
            manifest.verify(root, false).unwrap();
            manifest
        }

        #[test]
        fn a_stopped_same_version_repair_does_not_require_an_executable_old_tree() {
            use super::super::ServiceState;
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            let incoming = install_fixture(root);
            let mut upgrade = incoming.clone();
            upgrade.version = "1.1.0".into();
            let verify = |original_executes: bool| {
                let (installed, inventory) = InstalledRelease::inspect(root, true).unwrap();
                assert!(
                    installed
                        .validate_host_for_transaction(
                            &inventory,
                            Some(&incoming),
                            Some(ServiceState::Stopped)
                        )
                        .is_ok()
                );
                for (payload, service) in [
                    (None, Some(ServiceState::Stopped)),
                    (Some(&incoming), Some(ServiceState::Active)),
                    (Some(&incoming), Some(ServiceState::StopPending)),
                    (Some(&upgrade), Some(ServiceState::Stopped)),
                ] {
                    assert_eq!(
                        installed
                            .validate_host_for_transaction(&inventory, payload, service)
                            .is_ok(),
                        original_executes
                    );
                }
            };
            verify(true);
            fs::remove_file(root.join("media-runtime/licenses/notice.txt")).unwrap();
            verify(true);
            fs::remove_file(root.join(HOST)).unwrap();
            verify(false);
            fs::write(root.join(HOST), b"xyz").unwrap();
            verify(false);
        }

        #[test]
        fn pre_nsis_upgrade_retires_only_the_snapshotted_regular_wintun_lock() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("MioCube");
            let backup = temp.path().join("previous");
            fs::create_dir(&root).unwrap();
            for name in [HOST, CLI, "wintun.dll"] {
                fs::write(root.join(name), b"old").unwrap();
            }
            let lock = root.join("miocube-wintun.owner");
            fs::create_dir(&lock).unwrap();
            assert!(InstalledRelease::inspect(&root, true).is_err());
            fs::remove_dir(&lock).unwrap();
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(root.join(HOST), &lock).unwrap();
                assert!(InstalledRelease::inspect(&root, true).is_err());
                fs::remove_file(&lock).unwrap();
            }
            fs::write(&lock, b"").unwrap();
            assert!(InstalledRelease::inspect(&root, false).is_err());
            let (old, inventory) = InstalledRelease::inspect(&root, true).unwrap();
            assert_eq!(old, InstalledRelease::PreNsis);
            assert!(
                inventory
                    .iter()
                    .any(|f| f.path == "miocube-wintun.owner" && f.size == 0)
            );
            old.validate_snapshot(&inventory).unwrap();
            fs::write(root.join("unknown.dat"), b"keep").unwrap();
            assert!(InstalledRelease::inspect(&root, true).is_err());
            assert!(old.check_partial(&root, &inventory).is_err());
            assert_eq!(fs::read(root.join("unknown.dat")).unwrap(), b"keep");
            fs::remove_file(root.join("unknown.dat")).unwrap();

            fs::rename(&root, &backup).unwrap();
            let manifest = install_fixture(&root);
            fs::write(root.join(UNINSTALL), b"uninstall").unwrap();
            manifest.verify(&root, true).unwrap();
            assert!(!lock.exists());
            old.check_partial(&backup, &inventory).unwrap();
            fs::remove_file(backup.join("miocube-wintun.owner")).unwrap();
            old.check_partial(&backup, &inventory).unwrap();
        }

        #[test]
        fn adoption_rolls_back_the_exact_manifestless_tree_and_managed_inventory_stays_strict() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("MioCube");
            let backup = temp.path().join("previous");
            fs::create_dir_all(root.join("media-runtime")).unwrap();
            for name in required_payload(INSTALLER)
                .unwrap()
                .into_iter()
                .chain([".wintun-owner.json", "media-runtime/ffmpeg-receipt.json"])
            {
                fs::write(root.join(name), b"old").unwrap();
            }
            fs::write(root.join("miocube-wintun.owner"), b"").unwrap();
            let (old, inventory) = InstalledRelease::inspect(&root, true).unwrap();
            assert_eq!(old, InstalledRelease::PreNsis);
            old.validate_snapshot(&inventory).unwrap();
            fs::rename(&root, &backup).unwrap();
            let manifest = install_fixture(&root);
            fs::write(root.join(UNINSTALL), b"uninstall").unwrap();
            manifest.verify(&root, true).unwrap();
            for adoption in [false, true] {
                let (managed, snapshot) = InstalledRelease::inspect(&root, adoption).unwrap();
                assert_eq!(managed, InstalledRelease::Managed(manifest.clone()));
                managed.validate_snapshot(&snapshot).unwrap();
                assert_eq!(
                    install_mode(managed.version(), "1.0.0", true, true, false).unwrap(),
                    InstallMode::RepairSameVersion
                );
                assert!(matches!(
                    install_mode(managed.version(), "1.0.1", true, true, false).unwrap(),
                    InstallMode::Upgrade { .. }
                ));
            }
            fs::write(root.join("miocube-wintun.owner"), b"").unwrap();
            assert!(InstalledRelease::inspect(&root, true).is_err());
            fs::remove_file(root.join("miocube-wintun.owner")).unwrap();
            assert_eq!(
                file_rollback(true, backup.exists(), root.exists()).unwrap(),
                FileRollback::RestoreBackup { discard_new: true }
            );
            assert_eq!(old.inventory(&backup).unwrap(), inventory);
            fs::rename(&root, temp.path().join("discard")).unwrap();
            fs::rename(&backup, &root).unwrap();
            assert_eq!(old.inventory(&root).unwrap(), inventory);
            assert!(!root.join(MANIFEST).exists());
            assert_eq!(fs::read(root.join(".wintun-owner.json")).unwrap(), b"old");
            assert_eq!(fs::read(root.join("miocube-wintun.owner")).unwrap(), b"");
        }

        #[test]
        fn payload_covers_nested_media_and_detects_same_size_corruption() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            let manifest = install_fixture(root);
            assert_eq!(ReleaseManifest::read(root).unwrap(), manifest);
            let dll = required_payload(INSTALLER)
                .unwrap()
                .into_iter()
                .find(|path| path.starts_with("media-runtime/") && path.ends_with(".dll"))
                .unwrap();
            fs::remove_file(root.join(dll)).unwrap();
            assert!(manifest.verify(root, false).is_err());
            fs::write(root.join(dll), b"abc").unwrap();
            let nested = "media-runtime/licenses/notice.txt";
            fs::write(root.join(nested), b"abd").unwrap();
            assert!(manifest.verify(root, false).is_err());
            fs::write(root.join(nested), b"abc").unwrap();
            fs::write(root.join("media-runtime/extra.dll"), b"abc").unwrap();
            assert!(manifest.verify(root, false).is_err());
        }

        #[test]
        fn reject_traversal_duplicates_incomplete_media_and_bad_hashes() {
            let mut manifest = ReleaseManifest {
                version: "1.0.0".into(),
                arch: "x64".into(),
                files: required_payload(INSTALLER)
                    .unwrap()
                    .into_iter()
                    .map(|name| ReleaseFile {
                        path: name.into(),
                        size: 1,
                        sha256: "ab".repeat(32),
                    })
                    .collect(),
            };
            manifest.validate().unwrap();
            let mut file = manifest.files.pop().unwrap();
            assert!(manifest.validate().is_err());
            manifest.files.push(file.clone());
            let duplicate = manifest
                .files
                .iter()
                .find(|f| f.path.starts_with("media-runtime/"))
                .unwrap()
                .path
                .to_ascii_uppercase()
                .replace("MEDIA-RUNTIME/", "media-runtime/");
            for bad in [
                "media-runtime/../host",
                "media-runtime/aux.txt",
                duplicate.as_str(),
                "media-runtime/x:ads",
            ] {
                file.path = bad.into();
                manifest.files.push(file.clone());
                assert!(manifest.validate().is_err());
                manifest.files.pop();
            }
            manifest.files[0].sha256 = "no".into();
            assert!(manifest.validate().is_err());
        }

        #[test]
        fn desktop_autostart_linux_and_windows_hermetic_roundtrip() {
            let dir = tempfile::tempdir().unwrap();
            let exe = dir.path().join("MioCube Onboarding");

            assert!(!super::super::query_linux_desktop_autostart_in(dir.path()).unwrap());
            assert!(
                super::super::set_linux_desktop_autostart_in(dir.path(), true, Some(&exe)).unwrap()
            );
            assert!(super::super::query_linux_desktop_autostart_in(dir.path()).unwrap());
            let desktop_path = dir
                .path()
                .join("autostart")
                .join(super::super::LINUX_AUTOSTART_DESKTOP_FILENAME);
            let contents = std::fs::read_to_string(&desktop_path).unwrap();
            assert!(contents.contains("[Desktop Entry]"));
            assert!(contents.contains("--tray"));
            assert!(contents.contains("X-GNOME-Autostart-enabled=true"));

            assert!(!super::super::set_linux_desktop_autostart_in(dir.path(), false, None).unwrap());
            assert!(!super::super::query_linux_desktop_autostart_in(dir.path()).unwrap());
            assert!(!desktop_path.exists());
            // Disabling again when already absent stays idempotent.
            assert!(!super::super::set_linux_desktop_autostart_in(dir.path(), false, None).unwrap());

            // Windows desktop companion autostart (Option A): background service
            // AUTO_START never forces the desktop companion toggle to report true.
            let hkcu_run: std::cell::RefCell<Option<String>> = std::cell::RefCell::new(None);
            assert!(
                !super::super::query_windows_desktop_autostart_with(
                    || Ok(hkcu_run.borrow().clone()),
                    || Ok(false),
                )
                .unwrap()
            );
            assert!(
                !super::super::query_windows_desktop_autostart_with(
                    || Ok(hkcu_run.borrow().clone()),
                    || Ok(true),
                )
                .unwrap()
            );
            let win_exe =
                std::path::PathBuf::from(r"C:\Program Files\MioCube\MioCube-Onboarding.exe");
            assert!(
                super::super::set_windows_desktop_autostart_with(
                    true,
                    Some(&win_exe),
                    |cmd| {
                        *hkcu_run.borrow_mut() = Some(cmd.to_owned());
                        Ok(())
                    },
                    || {
                        *hkcu_run.borrow_mut() = None;
                        Ok(())
                    },
                )
                .unwrap()
            );
            assert_eq!(
                hkcu_run.borrow().as_deref(),
                Some(r#""C:\Program Files\MioCube\MioCube-Onboarding.exe" --tray"#)
            );
            assert!(
                super::super::query_windows_desktop_autostart_with(
                    || Ok(hkcu_run.borrow().clone()),
                    || Ok(false),
                )
                .unwrap()
            );
            assert!(
                !super::super::set_windows_desktop_autostart_with(
                    false,
                    None,
                    |_| unreachable!(),
                    || {
                        *hkcu_run.borrow_mut() = None;
                        Ok(())
                    },
                )
                .unwrap()
            );
            assert!(hkcu_run.borrow().is_none());
        }
    }
}

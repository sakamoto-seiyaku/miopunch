//! Service mode, machine data directory, and deterministic pipe naming.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

use super::ipc::PipeRole;

/// Default Windows SCM service name for production MioCube installations.
pub const DEFAULT_SERVICE_NAME: &str = "MioCubeHostService";

/// Fallback root used when `%PROGRAMDATA%` is unset or empty.
pub const DEFAULT_PROGRAM_DATA_FALLBACK: &str = r"C:\ProgramData";

/// Subdirectory created under `%PROGRAMDATA%` for machine-level service state.
pub const DEFAULT_DATA_SUBDIR: &str = "MioCube";

/// Maximum accepted ASCII length for a Windows SCM service name override.
pub const MAX_SERVICE_NAME_LEN: usize = 64;

/// Runtime mode for the single-binary Windows MioCube executable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServiceMode {
    Service,
    DesktopAgent,
    Tray,
    Standalone,
    InstallService,
    UninstallService,
}

/// Configuration shared by the Host service, Desktop agent, and SCM installer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServiceConfig {
    pub service_name: String,
    pub data_dir: PathBuf,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            service_name: DEFAULT_SERVICE_NAME.to_owned(),
            data_dir: Self::default_data_dir(),
        }
    }
}

impl ServiceConfig {
    /// Builds a validated `ServiceConfig`, defaulting `service_name` to
    /// [`DEFAULT_SERVICE_NAME`] and `data_dir` to `%ProgramData%\MioCube`.
    pub fn new(service_name: Option<String>, data_dir: Option<PathBuf>) -> Result<Self, String> {
        let service_name = match service_name {
            Some(name) => {
                validate_service_name(&name)?;
                name
            }
            None => DEFAULT_SERVICE_NAME.to_owned(),
        };
        let data_dir = data_dir.unwrap_or_else(Self::default_data_dir);
        Ok(Self {
            service_name,
            data_dir,
        })
    }

    /// Resolves the default machine-level data directory from `%PROGRAMDATA%`,
    /// falling back to `C:\ProgramData\MioCube`.
    pub fn default_data_dir() -> PathBuf {
        let program_data = std::env::var_os("PROGRAMDATA");
        default_data_dir_from(program_data.as_deref())
    }

    /// Returns `true` when this configuration targets a non-default service
    /// name (e.g. an isolated E2E test service that must not touch global
    /// autostart keys).
    pub fn is_custom_service_name(&self) -> bool {
        !self.service_name.eq_ignore_ascii_case(DEFAULT_SERVICE_NAME)
    }

    /// Human-readable display name registered in Windows SCM.
    pub fn display_name(&self) -> String {
        if self.is_custom_service_name() {
            format!("MioCube Host Service ({})", self.service_name)
        } else {
            "MioCube Host Service".to_owned()
        }
    }

    /// Deterministic local Named Pipe path for the `SYSTEM`-only Desktop agent.
    pub fn agent_pipe_name(&self) -> String {
        format!(
            r"\\.\pipe\MioCube.Agent.{}",
            sanitize_pipe_component(&self.service_name)
        )
    }

    /// Canonical on-disk directory holding the service's single `NativeClient`
    /// node identity. Both unattended startup (`ServiceClientCoordinator`) and
    /// onboarding (`ServiceNodeHost`) resolve through this helper so a newly
    /// onboarded service node always reopens cleanly across SCM restarts while
    /// preserving any existing legacy flat identity directly under `data_dir`.
    pub fn canonical_node_dir(data_dir: &Path) -> PathBuf {
        let nested = data_dir.join("node");
        if nested.exists() {
            return nested;
        }
        let has_direct_identity = data_dir.join("node.key").is_file()
            || data_dir.join("management.db").is_file()
            || data_dir.join("identity.key").is_file();
        if has_direct_identity {
            data_dir.to_path_buf()
        } else {
            nested
        }
    }

    /// Deterministic local Named Pipe path for the Session N User companion.
    pub fn user_pipe_name(&self) -> String {
        format!(
            r"\\.\pipe\MioCube.User.{}",
            sanitize_pipe_component(&self.service_name)
        )
    }

    /// Returns the deterministic pipe name for the given [`PipeRole`].
    pub fn pipe_name(&self, role: PipeRole) -> String {
        match role {
            PipeRole::Agent => self.agent_pipe_name(),
            PipeRole::UserCompanion | PipeRole::UserViewer | PipeRole::UserCollab => {
                self.user_pipe_name()
            }
        }
    }

    /// Directory where Host service, Desktop agent, and panic logs are stored.
    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    /// Builds the Windows SCM `lpBinaryPathName` command line for `--service`.
    pub fn service_command_line(&self, exe_path: &Path) -> String {
        let mut cmd = format!(
            "{} --service --service-name {}",
            quote_windows_arg(&exe_path.to_string_lossy()),
            quote_windows_arg(&self.service_name),
        );
        cmd.push_str(" --data-dir ");
        cmd.push_str(&quote_windows_arg(&self.data_dir.to_string_lossy()));
        cmd
    }

    /// Builds the Session N `SYSTEM` Desktop agent command line.
    pub fn desktop_agent_command_line(&self, exe_path: &Path) -> String {
        format!(
            "{} --desktop-agent --service-name {} --data-dir {}",
            quote_windows_arg(&exe_path.to_string_lossy()),
            quote_windows_arg(&self.service_name),
            quote_windows_arg(&self.data_dir.to_string_lossy()),
        )
    }

    /// Builds the machine-wide logon `Run\MioCube` command line for `--tray`.
    pub fn tray_autostart_command_line(exe_path: &Path) -> String {
        format!("{} --tray", quote_windows_arg(&exe_path.to_string_lossy()))
    }
}

/// Pure helper resolving `%PROGRAMDATA%\MioCube` with fallback.
pub fn default_data_dir_from(program_data: Option<&OsStr>) -> PathBuf {
    let base = program_data
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_PROGRAM_DATA_FALLBACK));
    base.join(DEFAULT_DATA_SUBDIR)
}

/// Validates an SCM service name override.
///
/// Permits ASCII letters, digits, `-`, `_`, and `.`, starting with an
/// alphanumeric byte, up to [`MAX_SERVICE_NAME_LEN`] characters.
pub fn validate_service_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("service name must not be empty".to_owned());
    }
    if name.len() > MAX_SERVICE_NAME_LEN {
        return Err(format!(
            "service name exceeds {MAX_SERVICE_NAME_LEN} characters"
        ));
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err("service name must start with an ASCII letter or digit".to_owned());
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(
            "service name may only contain ASCII letters, digits, '-', '_', or '.'".to_owned(),
        );
    }
    Ok(())
}

/// Sanitizes an arbitrary service name into a deterministic Named Pipe suffix.
pub fn sanitize_pipe_component(service_name: &str) -> String {
    let sanitized: String = service_name
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
                byte as char
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        DEFAULT_SERVICE_NAME.to_owned()
    } else {
        sanitized
    }
}

/// Quotes a single Windows command-line argument following Win32 `CommandLineToArgvW` rules.
pub fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.bytes().any(|b| matches!(b, b' ' | b'\t' | b'"')) {
        return arg.to_owned();
    }
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                quoted.push('\\');
            }
            quoted.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                quoted.push('\\');
            }
            backslashes = 0;
            quoted.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        quoted.push('\\');
    }
    quoted.push('"');
    quoted
}

/// Strips a Windows extended-length verbatim path prefix (`\\?\`) when present
/// so SCM command lines and registry entries remain compatible with Win32 parsers.
pub fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        path.to_path_buf()
    }
}

/// Validates that a production default-service executable path is located
/// inside an administrator-controlled directory (such as `%ProgramFiles%`,
/// `%ProgramFiles(x86)%`, or `%SystemRoot%`).
///
/// Custom `--service-name` isolated E2E test services bypass this restriction.
pub fn validate_production_install_path(
    exe_path: &Path,
    allowed_roots: &[(&str, PathBuf)],
) -> Result<(), String> {
    let clean_exe = normalize_windows_like_path(&strip_verbatim_prefix(exe_path));
    for (_env_name, root) in allowed_roots {
        if root.as_os_str().is_empty() {
            continue;
        }
        let clean_root = normalize_windows_like_path(&strip_verbatim_prefix(root));
        if clean_root.is_empty() {
            continue;
        }
        if clean_exe
            .strip_prefix(&clean_root)
            .is_some_and(|rest| rest.starts_with('/') && rest.len() > 1)
        {
            return Ok(());
        }
    }
    Err(format!(
        "refusing to install default production service outside administrator-controlled roots (%ProgramFiles%, %ProgramFiles(x86)%): '{}'; install under C:\\Program Files\\MioCube (or pass --service-name for an isolated test service)",
        strip_verbatim_prefix(exe_path).display()
    ))
}

fn normalize_windows_like_path(path: &Path) -> String {
    let mut normalized = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    while normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }
    normalized
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_default_data_dir_with_and_without_programdata() {
        let from_env = default_data_dir_from(Some(OsStr::new(r"D:\ProgData")));
        assert_eq!(from_env, PathBuf::from(r"D:\ProgData").join("MioCube"));

        let from_empty = default_data_dir_from(Some(OsStr::new("")));
        assert_eq!(
            from_empty,
            PathBuf::from(DEFAULT_PROGRAM_DATA_FALLBACK).join("MioCube")
        );

        let from_none = default_data_dir_from(None);
        assert_eq!(
            from_none,
            PathBuf::from(DEFAULT_PROGRAM_DATA_FALLBACK).join("MioCube")
        );
    }

    #[test]
    fn builds_deterministic_pipe_names_and_custom_service_detection() {
        let default_cfg =
            ServiceConfig::new(None, Some(PathBuf::from(r"C:\ProgramData\MioCube"))).unwrap();
        assert!(!default_cfg.is_custom_service_name());
        assert_eq!(
            default_cfg.agent_pipe_name(),
            r"\\.\pipe\MioCube.Agent.MioCubeHostService"
        );
        assert_eq!(
            default_cfg.user_pipe_name(),
            r"\\.\pipe\MioCube.User.MioCubeHostService"
        );
        assert_eq!(
            default_cfg.pipe_name(PipeRole::Agent),
            default_cfg.agent_pipe_name()
        );
        assert_eq!(
            default_cfg.pipe_name(PipeRole::UserCompanion),
            default_cfg.user_pipe_name()
        );

        let case_variant = ServiceConfig::new(
            Some("miocubehostservice".to_owned()),
            Some(PathBuf::from(r"C:\ProgramData\MioCube")),
        )
        .unwrap();
        assert!(!case_variant.is_custom_service_name());

        let custom = ServiceConfig::new(
            Some("MioCubeE2E_01".to_owned()),
            Some(PathBuf::from(r"C:\Temp\miocube-e2e")),
        )
        .unwrap();
        assert!(custom.is_custom_service_name());
        assert_eq!(
            custom.agent_pipe_name(),
            r"\\.\pipe\MioCube.Agent.MioCubeE2E_01"
        );
        assert_eq!(
            custom.user_pipe_name(),
            r"\\.\pipe\MioCube.User.MioCubeE2E_01"
        );
        assert_eq!(custom.logs_dir(), PathBuf::from(r"C:\Temp\miocube-e2e").join("logs"));
    }

    #[test]
    fn validates_and_sanitizes_service_names() {
        assert!(validate_service_name("MioCubeHostService").is_ok());
        assert!(validate_service_name("MioCube-Test_1.2").is_ok());
        assert!(validate_service_name("").is_err());
        assert!(validate_service_name("-leading-dash").is_err());
        assert!(validate_service_name("bad name").is_err());
        assert!(validate_service_name(r"bad\slash").is_err());
        assert!(validate_service_name("bad/slash").is_err());
        assert!(validate_service_name(&"a".repeat(MAX_SERVICE_NAME_LEN + 1)).is_err());

        assert_eq!(sanitize_pipe_component("MioCube Test/1"), "MioCube_Test_1");
        assert_eq!(sanitize_pipe_component(""), DEFAULT_SERVICE_NAME);
    }

    #[test]
    fn formats_windows_command_lines_with_spaces_quoted() {
        let cfg = ServiceConfig::new(
            Some("MioCubeTest".to_owned()),
            Some(PathBuf::from(r"C:\Program Files\MioCube Data")),
        )
        .unwrap();
        let exe = Path::new(r"C:\Program Files\MioCube\MioCube-Onboarding.exe");
        assert_eq!(
            cfg.service_command_line(exe),
            r#""C:\Program Files\MioCube\MioCube-Onboarding.exe" --service --service-name MioCubeTest --data-dir "C:\Program Files\MioCube Data""#
        );
        assert_eq!(
            cfg.desktop_agent_command_line(exe),
            r#""C:\Program Files\MioCube\MioCube-Onboarding.exe" --desktop-agent --service-name MioCubeTest --data-dir "C:\Program Files\MioCube Data""#
        );
        assert_eq!(
            ServiceConfig::tray_autostart_command_line(exe),
            r#""C:\Program Files\MioCube\MioCube-Onboarding.exe" --tray"#
        );
    }

    #[test]
    fn validates_production_install_path_against_admin_allowlist() {
        let allowed = vec![
            ("ProgramFiles", PathBuf::from(r"C:\Program Files")),
            ("ProgramFiles(x86)", PathBuf::from(r"C:\Program Files (x86)")),
            ("SystemRoot", PathBuf::from(r"C:\Windows")),
        ];

        assert!(
            validate_production_install_path(
                Path::new(r"\\?\C:\Program Files\MioCube\MioCube-Onboarding.exe"),
                &allowed
            )
            .is_ok()
        );
        assert!(
            validate_production_install_path(
                Path::new(r"C:\Users\alice\Downloads\MioCube-Onboarding.exe"),
                &allowed
            )
            .is_err()
        );
        assert!(
            validate_production_install_path(
                Path::new(r"\\?\C:\Users\alice\AppData\Local\Temp\MioCube-Onboarding.exe"),
                &allowed
            )
            .is_err()
        );
        assert!(
            validate_production_install_path(
                Path::new(r"C:\Users\Public\MioCube\MioCube-Onboarding.exe"),
                &allowed
            )
            .is_err()
        );
        assert!(
            validate_production_install_path(
                Path::new(r"C:\Program FilesEvil\MioCube\MioCube-Onboarding.exe"),
                &allowed
            )
            .is_err()
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\C:\Program Files\MioCube\app.exe")),
            PathBuf::from(r"C:\Program Files\MioCube\app.exe")
        );
    }
}

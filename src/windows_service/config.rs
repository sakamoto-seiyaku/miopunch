//! Service mode, machine data directory, and deterministic pipe naming.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use super::ipc::PipeRole;

#[path = "install_plan.rs"]
pub mod install_plan;

use miocube_types::host_ipc::ServicePipe;
pub use miocube_types::host_ipc::{
    DEFAULT_SERVICE_NAME, MAX_SERVICE_NAME_LEN, sanitize_pipe_component, validate_service_name,
};

/// Fallback root used when `%PROGRAMDATA%` is unset or empty.
pub const DEFAULT_PROGRAM_DATA_FALLBACK: &str = r"C:\ProgramData";

/// Subdirectory created under `%PROGRAMDATA%` for machine-level service state.
pub const DEFAULT_DATA_SUBDIR: &str = "MioCube";

pub const WINTUN_OWNER: &str = "miocube-wintun.owner";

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
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ServiceConfig {
    pub service_name: String,
    pub data_dir: PathBuf,
    /// Optional SID allowed to perform daily CLI writes from the active console logon.
    #[serde(default)]
    pub operator_sid: Option<String>,
}

/// Live source of an Operator grant. Admin authentication is independent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EffectiveOperator {
    Delegated(String),
    ExplicitlyCleared,
    ConfigFallback(Option<String>),
}

impl EffectiveOperator {
    pub fn sid(&self) -> Option<&str> {
        match self {
            Self::Delegated(sid) => Some(sid),
            Self::ExplicitlyCleared => None,
            Self::ConfigFallback(sid) => sid.as_deref(),
        }
    }
}

// Persisted records may be edited outside the CLI. Accept the SID syntax
// understood by the Windows operator setter; never grant a malformed value.
fn checked_sid(sid: String) -> Result<String, String> {
    miocube_types::host_ipc::operator_sid(&sid)
        .map_err(|_| "invalid Windows operator SID".to_owned())
}

/// Read for each Windows request; on error pass no Operator SID to token classification.
pub fn resolve_effective_operator_sid(data_dir: &Path) -> Result<EffectiveOperator, String> {
    match crate::local_api::LocalApiServer::load_operator(data_dir).map_err(|e| e.to_string())? {
        Some(Some(sid)) => Ok(EffectiveOperator::Delegated(checked_sid(sid)?)),
        Some(None) => Ok(EffectiveOperator::ExplicitlyCleared),
        None => {
            let path = data_dir.join("service-config.json");
            let config = match std::fs::read(&path) {
                Ok(bytes) => serde_json::from_slice::<ServiceConfig>(&bytes)
                    .map_err(|e| format!("invalid {}: {e}", path.display()))?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(EffectiveOperator::ConfigFallback(None));
                }
                Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
            };
            Ok(EffectiveOperator::ConfigFallback(
                config.operator_sid.map(checked_sid).transpose()?,
            ))
        }
    }
}

pub(crate) use crate::local_api::{NodeDirectory, resolve_node_directory};

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            service_name: DEFAULT_SERVICE_NAME.to_owned(),
            data_dir: Self::default_data_dir(),
            operator_sid: None,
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
            operator_sid: None,
        })
    }

    /// Resolves the default machine-level data directory from `%PROGRAMDATA%`,
    /// falling back to `C:\ProgramData\MioCube`.
    pub fn default_data_dir() -> PathBuf {
        let program_data = std::env::var_os("PROGRAMDATA");
        default_data_dir_from(program_data.as_deref())
    }

    /// Match an explicit share target against the service actually attached.
    pub fn matches_service(&self, requested: &str) -> bool {
        validate_service_name(requested).is_ok()
            && self.service_name.eq_ignore_ascii_case(requested)
    }

    /// Returns `true` when this configuration targets a non-default service
    /// name (e.g. an isolated E2E test service that must not touch global
    /// autostart keys).
    pub fn is_custom_service_name(&self) -> bool {
        !self.matches_service(DEFAULT_SERVICE_NAME)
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
        ServicePipe::Agent.path(&self.service_name)
    }

    /// Deterministic local Named Pipe path for the Session N User companion.
    pub fn user_pipe_name(&self) -> String {
        ServicePipe::User.path(&self.service_name)
    }

    /// Deterministic local Named Pipe path for the separate console CLI.
    pub fn cli_pipe_name(&self) -> String {
        ServicePipe::Cli.path(&self.service_name)
    }

    /// Returns the deterministic pipe name for the given [`PipeRole`].
    pub fn pipe_name(&self, role: PipeRole) -> String {
        match role {
            PipeRole::Agent => self.agent_pipe_name(),
            PipeRole::Cli => self.cli_pipe_name(),
            PipeRole::UserCompanion
            | PipeRole::UserViewer
            | PipeRole::UserCollab
            | PipeRole::UserFileData
            | PipeRole::UserElevatedControl => self.user_pipe_name(),
        }
    }

    /// Directory where Host service, Desktop agent, and panic logs are stored.
    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    /// Optional JSON settings stored in the protected service state directory.
    pub fn settings_path(&self) -> PathBuf {
        self.data_dir.join("service-config.json")
    }

    /// Loads persisted operator policy and prepares CLI staging for this SCM
    /// start. SCM arguments still choose the service name and state directory.
    #[cfg(windows)]
    pub(crate) fn load_operator_sid(&mut self) -> Result<(), String> {
        // This runs after machine-state verification, before the runtime
        // starts its CLI listener. The installer does not sweep live staging.
        crate::local_api::LocalApiServer::prepare_machine_file_staging(&self.data_dir).map_err(
            |err| {
                format!(
                    "cannot prepare CLI file staging in '{}': {err}",
                    self.data_dir.display()
                )
            },
        )?;
        // A corrupt delegation must not prevent startup or Admin token checks.
        self.operator_sid = resolve_effective_operator_sid(&self.data_dir)
            .ok()
            .and_then(|operator| operator.sid().map(str::to_owned));
        Ok(())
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

#[cfg(windows)]
pub use crate::native_files::win32_wide_path;

#[cfg(windows)]
pub use machine_data::reject_machine_state_output;

#[cfg(windows)]
pub(crate) use machine_data::{
    MachineDataGuard, WintunDevice, WintunLease, create_protected_directory, create_protected_file,
    harden_protected_tree, is_protected_machine_path, open_input_ledger, prepare_machine_data,
    verify_replacement_source,
};

#[cfg(windows)]
mod machine_data {
    use std::{
        ffi::c_void,
        fs::{self, File, OpenOptions},
        io,
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            fs::OpenOptionsExt,
            io::{AsRawHandle, FromRawHandle},
        },
        path::{Component, Path, PathBuf, Prefix},
        sync::{Arc, Mutex},
    };

    use windows::{
        Win32::{
            Foundation::{ERROR_SHARING_VIOLATION, HANDLE, HLOCAL, LocalFree},
            Security::{
                ACCESS_ALLOWED_ACE, ACE_HEADER, ACL,
                Authorization::{
                    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
                    SDDL_REVISION_1, SE_FILE_OBJECT, SetSecurityInfo,
                },
                DACL_SECURITY_INFORMATION, GetAce, GetSecurityDescriptorControl,
                GetSecurityDescriptorDacl, IsWellKnownSid, OWNER_SECURITY_INFORMATION,
                PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
                SECURITY_ATTRIBUTES, WinBuiltinAdministratorsSid, WinLocalSystemSid,
            },
            Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, FILE_ATTRIBUTE_DIRECTORY,
                FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
                FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_READ_DATA,
                FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
                READ_CONTROL, WRITE_DAC, WRITE_OWNER,
            },
            System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, MAXIMUM_ALLOWED},
        },
        core::{BOOL, PCWSTR, w},
    };

    use super::{DEFAULT_DATA_SUBDIR, ServiceConfig, win32_wide_path};

    // Do not inherit the installer's token-default owner; an individual owner
    // could retain permission to rewrite the DACL without an elevated token.
    const DIRECTORY_SDDL: PCWSTR = w!("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
    const FILE_SDDL: PCWSTR = w!("D:P(A;;FA;;;SY)(A;;FA;;;BA)");
    const NEW_FILE_SDDL: PCWSTR = w!("O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)");

    static PROTECTED_ROOTS: Mutex<Vec<Arc<ProtectedRoot>>> = Mutex::new(Vec::new());

    #[derive(PartialEq)]
    enum RootUse {
        Service,
        Offline,
    }

    struct ProtectedRoot {
        path: PathBuf,
        usage: RootUse,
        _pins: Vec<File>,
    }

    pub(crate) struct MachineDataGuard(Arc<ProtectedRoot>);

    impl Drop for MachineDataGuard {
        fn drop(&mut self) {
            let mut roots = PROTECTED_ROOTS.lock().unwrap_or_else(|e| e.into_inner());
            roots.retain(|root| !Arc::ptr_eq(root, &self.0));
        }
    }

    #[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(crate) struct WintunDevice {
        pub(crate) guid: String,
        pub(crate) instance: String,
    }

    /// The service guard pins the configured state tree, not the executable
    /// directory. A temporary offline inspection never selects an adapter root.
    pub(crate) struct WintunLease {
        file: File,
        device: Option<WintunDevice>,
        _root: Arc<ProtectedRoot>,
    }

    impl WintunLease {
        pub(crate) fn acquire() -> io::Result<Self> {
            let roots = PROTECTED_ROOTS.lock().unwrap_or_else(|e| e.into_inner());
            Self::acquire_from(&roots)
        }

        fn acquire_from(roots: &[Arc<ProtectedRoot>]) -> io::Result<Self> {
            use std::io::Read;
            let mut services = roots.iter().filter(|root| root.usage == RootUse::Service);
            let root = services
                .next()
                .filter(|_| services.next().is_none())
                .ok_or_else(|| io::Error::other("expected exactly one secured service root"))?;
            let descriptor = Descriptor::from_sddl(NEW_FILE_SDDL)?;
            let mut file = exclusive_file(
                &root.path.join(super::WINTUN_OWNER),
                &descriptor,
                FileMode::Lease,
            )?;
            if object_is_dir(&file)?
                || !acl_matches(HANDLE(file.as_raw_handle()), descriptor.dacl()?)?
                || file.metadata()?.len() > 4096
            {
                return Err(io::Error::other("invalid protected Wintun record"));
            }
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            let device = if bytes.is_empty() {
                None
            } else {
                Some(serde_json::from_slice(&bytes)?)
            };
            Ok(Self {
                file,
                device,
                _root: root.clone(),
            })
        }

        pub(crate) fn device(&self) -> Option<&WintunDevice> {
            self.device.as_ref()
        }

        pub(crate) fn owns(&self, device: &WintunDevice) -> bool {
            self.device().is_some_and(|record| {
                record.guid.eq_ignore_ascii_case(&device.guid)
                    && record.instance.eq_ignore_ascii_case(&device.instance)
            })
        }

        pub(crate) fn persist(&mut self, device: Option<WintunDevice>) -> io::Result<()> {
            use std::io::{Seek, Write};
            let bytes = device
                .as_ref()
                .map(serde_json::to_vec)
                .transpose()?
                .unwrap_or_default();
            if bytes.len() > 4096 {
                return Err(io::Error::other("oversized Wintun record"));
            }
            self.file.rewind()?;
            self.file.write_all(&bytes)?;
            self.file.set_len(bytes.len() as u64)?;
            self.file.sync_all()?;
            self.device = device;
            Ok(())
        }
    }

    // Both SCM startup and install already hold this guard across their use
    // of state. Match actual directory paths, including onboarding's siblings
    // of `node`, rather than the process arguments or a default %ProgramData%.
    pub(crate) fn is_protected_machine_path(path: &Path) -> io::Result<bool> {
        let roots = PROTECTED_ROOTS.lock().unwrap_or_else(|e| e.into_inner());
        if roots.is_empty() {
            return Ok(false);
        }
        let parent = resolve_existing_ancestors(
            path.parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new(".")),
        )?;
        Ok(roots
            .iter()
            .any(|root| path_is_in_tree(&parent, &root.path)))
    }

    fn resolve_existing_ancestors(path: &Path) -> io::Result<PathBuf> {
        let absolute = std::path::absolute(path)?;
        for ancestor in absolute.ancestors() {
            match ancestor.canonicalize() {
                Ok(mut resolved) => {
                    let suffix = absolute.strip_prefix(ancestor).expect("ancestor of path");
                    if !suffix.as_os_str().is_empty() {
                        resolved.push(suffix);
                    }
                    return Ok(resolved);
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        Err(io::ErrorKind::NotFound.into())
    }

    fn path_is_in_tree(path: &Path, root: &Path) -> bool {
        let mut path = path.components();
        root.components().all(|root_part| {
            path.next().is_some_and(|part| {
                part.as_os_str()
                    .as_encoded_bytes()
                    .eq_ignore_ascii_case(root_part.as_os_str().as_encoded_bytes())
            })
        })
    }

    fn known_machine_root(path: &Path) -> io::Result<Option<PathBuf>> {
        use windows_sys::Win32::{
            System::Com::CoTaskMemFree,
            UI::Shell::{FOLDERID_ProgramData, SHGetKnownFolderPath},
        };

        // Consult the Windows known folder as well as ServiceConfig's default:
        // a caller's PROGRAMDATA environment can differ from the service's.
        let mut value = std::ptr::null_mut();
        let result = unsafe {
            SHGetKnownFolderPath(&FOLDERID_ProgramData, 0, std::ptr::null_mut(), &mut value)
        };
        let program_data = if result >= 0 && !value.is_null() {
            let len = (0..).take_while(|&i| unsafe { *value.add(i) != 0 }).count();
            Some(std::ffi::OsString::from_wide(unsafe {
                std::slice::from_raw_parts(value, len)
            }))
        } else {
            None
        };
        unsafe { CoTaskMemFree(value.cast()) };
        let program_data = program_data.ok_or_else(|| {
            if result < 0 {
                win32_error(windows::core::Error::from_hresult(windows::core::HRESULT(
                    result,
                )))
            } else {
                io::Error::other("Windows did not return the ProgramData directory")
            }
        })?;
        let path = resolve_existing_ancestors(path)?;
        for root in [
            PathBuf::from(program_data).join(DEFAULT_DATA_SUBDIR),
            ServiceConfig::default_data_dir(),
        ] {
            if root.is_absolute() {
                let root = match resolve_existing_ancestors(&root) {
                    // A non-elevated CLI need not be able to open the protected
                    // directory to export to an unrelated location.
                    Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                        resolve_existing_ancestors(root.parent().expect("ProgramData parent"))?
                            .join(DEFAULT_DATA_SUBDIR)
                    }
                    result => result?,
                };
                if path_is_in_tree(&path, &root) {
                    return Ok(Some(root));
                }
            }
        }
        Ok(None)
    }

    /// Rejects user-owned output in the Windows service state tree before
    /// a caller allocates staging or a sibling host lease.
    pub fn reject_machine_state_output(path: &Path) -> io::Result<()> {
        if known_machine_root(path)?.is_some() || is_protected_machine_path(path)? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "choose a destination outside the protected MioCube machine state directory",
            ));
        }
        Ok(())
    }

    struct Descriptor(PSECURITY_DESCRIPTOR);

    impl Descriptor {
        fn from_sddl(sddl: PCWSTR) -> io::Result<Self> {
            let mut descriptor = Self(PSECURITY_DESCRIPTOR::default());
            // SAFETY: sddl is a static wide string and the output is owned by descriptor.
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl,
                    SDDL_REVISION_1,
                    &mut descriptor.0,
                    None,
                )
            }
            .map_err(win32_error)?;
            Ok(descriptor)
        }

        fn dacl(&self) -> io::Result<*mut ACL> {
            let mut present = BOOL::default();
            let mut defaulted = BOOL::default();
            let mut dacl = std::ptr::null_mut();
            // SAFETY: descriptor owns a valid security descriptor and all outputs are writable.
            unsafe { GetSecurityDescriptorDacl(self.0, &mut present, &mut dacl, &mut defaulted) }
                .map_err(win32_error)?;
            if !present.as_bool() || dacl.is_null() {
                return Err(io::Error::other("service state DACL is missing"));
            }
            Ok(dacl)
        }
    }

    impl Drop for Descriptor {
        fn drop(&mut self) {
            if !self.0.0.is_null() {
                // SAFETY: both APIs returning descriptors allocate with LocalAlloc.
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(self.0.0)));
                }
            }
        }
    }

    fn win32_error(error: windows::core::Error) -> io::Error {
        io::Error::from_raw_os_error(
            crate::windows_service::ipc::decode_win32_error_from_hresult(error.code().0),
        )
    }

    fn create_directory(path: &Path, descriptor: &Descriptor) -> io::Result<()> {
        match create_directory_new(path, descriptor) {
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            result => result,
        }
    }

    fn create_directory_new(path: &Path, descriptor: &Descriptor) -> io::Result<()> {
        let path = win32_wide_path(path)?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0.0,
            bInheritHandle: false.into(),
        };
        // SAFETY: path is NUL-terminated and the descriptor lives through the call.
        unsafe { CreateDirectoryW(PCWSTR(path.as_ptr()), Some(&attributes)) }.map_err(win32_error)
    }

    fn open_object(path: &Path, access: u32, require_directory: bool) -> io::Result<File> {
        // On NTFS, a directory pin needs write sharing to allow child renames.
        // Omit delete sharing to prevent renaming or deleting the pinned object.
        let share_mode = if require_directory {
            FILE_SHARE_READ | FILE_SHARE_WRITE
        } else {
            FILE_SHARE_READ
        };
        open_object_with_share(path, access, share_mode.0)
    }

    fn open_object_with_share(path: &Path, access: u32, share: u32) -> io::Result<File> {
        OpenOptions::new()
            .access_mode(access)
            .share_mode(share)
            .custom_flags((FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS).0)
            .open(path)
    }

    fn object_is_dir(file: &File) -> io::Result<bool> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: file owns the live handle, and info is writable.
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
            .map_err(win32_error)?;
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(io::Error::other(
                "reparse points are not allowed in service state paths",
            ));
        }
        let directory = info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
        if !directory && info.nNumberOfLinks != 1 {
            return Err(io::Error::other(
                "hard-linked files are not allowed in service state",
            ));
        }
        Ok(directory)
    }

    fn trusted_sid(sid: PSID) -> bool {
        // SAFETY: callers supply either null or a valid SID in a Win32 descriptor.
        !sid.0.is_null()
            && unsafe {
                IsWellKnownSid(sid, WinLocalSystemSid).as_bool()
                    || IsWellKnownSid(sid, WinBuiltinAdministratorsSid).as_bool()
            }
    }

    fn offline_migration_required() -> io::Error {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing to adopt legacy service state live; stop the service and migrate offline by copying trusted state into freshly created directories and files owned by and accessible only to SYSTEM or Administrators (do not move the old objects or repair their DACLs in place)",
        )
    }

    /// Only known allow ACEs for trusted principals may be normalized in place.
    /// This also excludes non-admin readers: machine DPAPI itself does not
    /// prevent a reader on this machine from decrypting a copied envelope.
    fn check_trusted_dacl(dacl: *const ACL) -> io::Result<()> {
        if dacl.is_null() {
            return Err(offline_migration_required());
        }
        // SAFETY: dacl points into a live descriptor returned by Win32.
        let count = unsafe { (*dacl).AceCount };
        for index in 0..u32::from(count) {
            let mut ace: *mut c_void = std::ptr::null_mut();
            // SAFETY: GetAce returns an ACE inside dacl. Only interpret the SID
            // layout of ordinary, well-formed access-allowed ACEs.
            unsafe {
                GetAce(dacl, index, &mut ace).map_err(win32_error)?;
                let header = &*ace.cast::<ACE_HEADER>();
                if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE
                    || usize::from(header.AceSize) < size_of::<ACCESS_ALLOWED_ACE>()
                {
                    return Err(offline_migration_required());
                }
                let sid = &raw mut (*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart;
                if !trusted_sid(PSID(sid.cast())) {
                    return Err(offline_migration_required());
                }
            }
        }
        Ok(())
    }

    fn acl_matches(handle: HANDLE, expected: *const ACL) -> io::Result<bool> {
        let mut descriptor = Descriptor(PSECURITY_DESCRIPTOR::default());
        let mut owner = PSID::default();
        let mut actual = std::ptr::null_mut();
        // SAFETY: the owner and ACL outputs point into descriptor, which owns their storage.
        let result = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                Some(&mut owner),
                None,
                Some(&mut actual),
                None,
                Some(&mut descriptor.0),
            )
        };
        result.ok().map_err(win32_error)?;

        if !trusted_sid(owner) {
            return Err(offline_migration_required());
        }
        check_trusted_dacl(actual)?;

        let mut control = 0u16;
        let mut revision = 0u32;
        // SAFETY: descriptor is valid and both outputs are writable.
        unsafe { GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) }
            .map_err(win32_error)?;
        if control & SE_DACL_PROTECTED.0 == 0 {
            return Ok(false);
        }

        // SAFETY: both ACLs are valid and live in their respective descriptors.
        let count = unsafe { (*expected).AceCount };
        if unsafe { (*actual).AceCount } != count {
            return Ok(false);
        }
        for index in 0..u32::from(count) {
            let mut actual_ace: *mut c_void = std::ptr::null_mut();
            let mut expected_ace: *mut c_void = std::ptr::null_mut();
            // SAFETY: GetAce returns pointers into the valid ACLs above.
            unsafe {
                GetAce(actual, index, &mut actual_ace).map_err(win32_error)?;
                GetAce(expected, index, &mut expected_ace).map_err(win32_error)?;
                let actual_size = (*actual_ace.cast::<ACE_HEADER>()).AceSize as usize;
                let expected_size = (*expected_ace.cast::<ACE_HEADER>()).AceSize as usize;
                if actual_size != expected_size
                    || std::slice::from_raw_parts(actual_ace.cast::<u8>(), actual_size)
                        != std::slice::from_raw_parts(expected_ace.cast::<u8>(), expected_size)
                {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn harden_object(
        path: &Path,
        directories: *const ACL,
        files: *const ACL,
        require_directory: bool,
    ) -> io::Result<(File, bool)> {
        // Keep FILE_READ_DATA: on NTFS, omitting delete sharing on a
        // metadata-only handle does not stop renames of the pinned object.
        let read_access = (FILE_READ_DATA | FILE_READ_ATTRIBUTES | READ_CONTROL).0;
        let pin = open_object(path, read_access, require_directory)?;
        let directory = object_is_dir(&pin)?;
        if require_directory && !directory {
            return Err(io::Error::other("expected a directory"));
        }
        let expected = if directory { directories } else { files };
        if acl_matches(HANDLE(pin.as_raw_handle()), expected)? {
            return Ok((pin, directory));
        }

        // Only a trusted-only DACL can reach this point. Directory repair uses
        // MAXIMUM_ALLOWED to suppress ACL propagation. On files, request only
        // ACL access: a log reader need not have shared DELETE access.
        let pin = if directory {
            drop(pin);
            None
        } else {
            Some(pin)
        };
        {
            let repair = if directory {
                open_object(path, MAXIMUM_ALLOWED, true)?
            } else {
                open_object_with_share(
                    path,
                    (READ_CONTROL | WRITE_DAC | WRITE_OWNER).0,
                    (FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0,
                )?
            };
            let handle = HANDLE(repair.as_raw_handle());
            if object_is_dir(&repair)? != directory {
                return Err(io::Error::other("service state object changed type"));
            }
            if !acl_matches(handle, expected)? {
                // SAFETY: handle and expected are live. MAXIMUM_ALLOWED prevents
                // automatic propagation; we inspect and protect each child ourselves.
                unsafe {
                    SetSecurityInfo(
                        handle,
                        SE_FILE_OBJECT,
                        DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                        None,
                        None,
                        Some(expected),
                        None,
                    )
                }
                .ok()
                .map_err(win32_error)?;
            }
        }

        let pin = match pin {
            Some(pin) => pin,
            None => open_object(path, read_access, require_directory)?,
        };
        if object_is_dir(&pin)? != directory || !acl_matches(HANDLE(pin.as_raw_handle()), expected)?
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "could not verify the protected service state DACL",
            ));
        }
        Ok((pin, directory))
    }

    fn harden_children(
        root: &Path,
        directories: *const ACL,
        files: *const ACL,
    ) -> Result<(), String> {
        for entry in fs::read_dir(root).map_err(|err| path_error(root, err))? {
            let entry = entry.map_err(|err| path_error(root, err))?;
            let path = entry.path();
            let require_directory = entry
                .file_type()
                .map_err(|err| path_error(&path, err))?
                .is_dir();
            let (_pin, directory) = harden_object(&path, directories, files, require_directory)
                .map_err(|err| path_error(&path, err))?;
            if directory {
                harden_children(&path, directories, files)?;
            }
        }
        Ok(())
    }

    /// Protects a new service state object and releases its pin before publication.
    pub(crate) fn harden_protected_tree(path: &Path) -> io::Result<()> {
        if !is_protected_machine_path(path)? {
            return Ok(());
        }

        let directories = Descriptor::from_sddl(DIRECTORY_SDDL)?;
        let files = Descriptor::from_sddl(FILE_SDDL)?;
        let directory_dacl = directories.dacl()?;
        let file_dacl = files.dacl()?;
        let require_directory = fs::symlink_metadata(path)?.is_dir();
        let (_pin, directory) = harden_object(path, directory_dacl, file_dacl, require_directory)?;
        if directory {
            harden_children(path, directory_dacl, file_dacl).map_err(io::Error::other)?;
        }
        drop(_pin);
        Ok(())
    }

    /// Creates a new directory with the final service descriptor, never
    /// adopting an existing path as a fresh staging directory.
    pub(crate) fn create_protected_directory(path: &Path) -> io::Result<File> {
        let descriptor = Descriptor::from_sddl(DIRECTORY_SDDL)?;
        create_directory_new(path, &descriptor)?;
        let result = pin_protected_directory(path, &descriptor);
        if result.is_err() {
            let _ = fs::remove_dir(path);
        }
        result
    }

    pub(crate) fn read_transaction_file(path: &Path) -> io::Result<File> {
        let file = open_object(
            path,
            (FILE_READ_DATA | FILE_READ_ATTRIBUTES | READ_CONTROL).0,
            false,
        )?;
        let descriptor = Descriptor::from_sddl(NEW_FILE_SDDL)?;
        if object_is_dir(&file)? || !acl_matches(HANDLE(file.as_raw_handle()), descriptor.dacl()?)?
        {
            return Err(io::Error::other("invalid protected transaction file"));
        }
        Ok(file)
    }

    pub(crate) fn pin_transaction_directory(path: &Path) -> io::Result<File> {
        pin_protected_directory(path, &Descriptor::from_sddl(DIRECTORY_SDDL)?)
    }

    fn pin_protected_directory(path: &Path, descriptor: &Descriptor) -> io::Result<File> {
        let file = open_object(
            path,
            (FILE_READ_DATA | FILE_READ_ATTRIBUTES | READ_CONTROL).0,
            true,
        )?;
        if !object_is_dir(&file)? || !acl_matches(HANDLE(file.as_raw_handle()), descriptor.dacl()?)?
        {
            return Err(offline_migration_required());
        }
        Ok(file)
    }

    pub(crate) fn create_protected_file(path: &Path) -> io::Result<File> {
        exclusive_file(path, &Descriptor::from_sddl(NEW_FILE_SDDL)?, FileMode::New)
    }

    /// Open once per agent input owner, without truncating recovery slots.
    /// The caller supplies its journal path under the secured machine root.
    pub(crate) fn open_input_ledger(path: &Path) -> io::Result<File> {
        let descriptor = Descriptor::from_sddl(NEW_FILE_SDDL)?;
        let file = exclusive_file(path, &descriptor, FileMode::Lease)?;
        if object_is_dir(&file)? || !acl_matches(HANDLE(file.as_raw_handle()), descriptor.dacl()?)?
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "invalid input ledger",
            ));
        }
        Ok(file)
    }

    enum FileMode {
        New,
        Lease,
    }

    /// Keep sharing disabled continuously, including first creation. An
    /// existing lease record must be inspected without following a reparse point.
    fn exclusive_file(path: &Path, descriptor: &Descriptor, mode: FileMode) -> io::Result<File> {
        use windows_sys::Win32::{
            Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE},
            Security::SECURITY_ATTRIBUTES,
            Storage::FileSystem::{CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, OPEN_ALWAYS},
        };

        let (access, disposition, flags) = match mode {
            FileMode::New => (GENERIC_WRITE, CREATE_NEW, FILE_ATTRIBUTE_NORMAL),
            FileMode::Lease => (
                GENERIC_READ | GENERIC_WRITE,
                OPEN_ALWAYS,
                FILE_FLAG_OPEN_REPARSE_POINT.0,
            ),
        };
        let name = win32_wide_path(path)?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0.0,
            bInheritHandle: 0,
        };
        // SAFETY: name is NUL terminated and attributes borrows a live descriptor.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                access,
                0,
                &attributes,
                disposition,
                flags,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateFileW returned a new owned handle.
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    /// Offline replacement has no SCM guard. For a service source, secure the
    /// existing tree and keep the source directory pinned while consuming its
    /// credentials. Never bootstrap a new machine root from an offline read.
    pub(crate) fn verify_replacement_source(path: &Path) -> io::Result<Option<MachineDataGuard>> {
        let key = path.join("node.key");
        if is_protected_machine_path(&key)? {
            return Ok(None);
        }
        let service_root = known_machine_root(path)?;
        if service_root.is_none() && !super::machine_dpapi::has_envelope(&key)? {
            return Ok(None);
        }

        let source = path.canonicalize()?;
        let directories = Descriptor::from_sddl(DIRECTORY_SDDL)?;
        let files = Descriptor::from_sddl(FILE_SDDL)?;
        let directory_dacl = directories.dacl()?;
        let file_dacl = files.dacl()?;
        let mut pins = Vec::new();
        // For custom roots the explicit source itself must be trustworthy.
        // For the default root, also verify and pin the managed ancestors.
        for directory in source.ancestors() {
            let (pin, _) = harden_object(directory, directory_dacl, file_dacl, true)?;
            pins.push(pin);
            if service_root
                .as_ref()
                .is_none_or(|root| path_is_in_tree(root, directory))
            {
                break;
            }
        }
        harden_children(&source, directory_dacl, file_dacl).map_err(io::Error::other)?;
        Ok(Some(register_root(source, pins, RootUse::Offline)))
    }

    fn register_root(path: PathBuf, pins: Vec<File>, usage: RootUse) -> MachineDataGuard {
        let root = Arc::new(ProtectedRoot {
            path,
            usage,
            _pins: pins,
        });
        PROTECTED_ROOTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(root.clone());
        MachineDataGuard(root)
    }

    fn path_error(path: &Path, error: io::Error) -> String {
        if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION.0 as i32) {
            return format!(
                "cannot verify service state at '{}': another handle blocks verification; stop MioCube and close other handles before retrying. If legacy state grants untrusted write access, migrate it offline into freshly protected objects",
                path.display(),
            );
        }
        format!(
            "cannot secure service state at '{}': {error}",
            path.display()
        )
    }

    /// Protects the state tree before any logs, config, or node state are opened.
    /// Keep the returned handles alive while using paths under the secured root.
    pub(crate) fn prepare_machine_data(config: &ServiceConfig) -> Result<MachineDataGuard, String> {
        secure_machine_data(config, RootUse::Service)
    }

    pub(crate) fn pin_offline_profile(config: &ServiceConfig) -> Result<MachineDataGuard, String> {
        secure_machine_data(config, RootUse::Offline)
    }

    fn secure_machine_data(
        config: &ServiceConfig,
        usage: RootUse,
    ) -> Result<MachineDataGuard, String> {
        let invalid_path = || {
            format!(
                "expected an absolute local service state directory: '{}'",
                config.data_dir.display()
            )
        };
        let mut parts = config.data_dir.components().peekable();
        let Some(Component::Prefix(prefix)) = parts.next() else {
            return Err(invalid_path());
        };
        if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
            || parts.next() != Some(Component::RootDir)
            || parts.peek().is_none()
        {
            return Err(invalid_path());
        }
        let mut path = PathBuf::from(prefix.as_os_str());
        path.push(r"\");

        let directories = Descriptor::from_sddl(DIRECTORY_SDDL)
            .map_err(|err| path_error(&config.data_dir, err))?;
        let files =
            Descriptor::from_sddl(FILE_SDDL).map_err(|err| path_error(&config.data_dir, err))?;
        let directory_dacl = directories
            .dacl()
            .map_err(|err| path_error(&config.data_dir, err))?;
        let file_dacl = files
            .dacl()
            .map_err(|err| path_error(&config.data_dir, err))?;
        // Build from the drive root, keeping previously inspected ancestors pinned.
        let mut pinned = Vec::new();
        while let Some(part) = parts.next() {
            let Component::Normal(name) = part else {
                return Err(invalid_path());
            };
            if name.encode_wide().any(|unit| matches!(unit, 0 | 58))
                || name.to_string_lossy().ends_with(['.', ' '])
            {
                return Err(invalid_path());
            }
            path.push(name);
            if parts.peek().is_none() {
                break;
            }
            let handle = match open_object(&path, (FILE_READ_DATA | FILE_READ_ATTRIBUTES).0, true) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    create_directory(&path, &directories).map_err(|err| path_error(&path, err))?;
                    let (pin, _) = harden_object(&path, directory_dacl, file_dacl, true)
                        .map_err(|err| path_error(&path, err))?;
                    pin
                }
                result => result.map_err(|err| path_error(&path, err))?,
            };
            if !object_is_dir(&handle).map_err(|err| path_error(&path, err))? {
                return Err(path_error(&path, io::Error::other("expected a directory")));
            }
            pinned.push(handle);
        }

        create_directory(&path, &directories).map_err(|err| path_error(&path, err))?;
        let (root, _) = harden_object(&path, directory_dacl, file_dacl, true)
            .map_err(|err| path_error(&path, err))?;
        pinned.push(root);

        let logs = config.logs_dir();
        create_directory(&logs, &directories).map_err(|err| path_error(&logs, err))?;
        let (log_dir, _) = harden_object(&logs, directory_dacl, file_dacl, true)
            .map_err(|err| path_error(&logs, err))?;
        pinned.push(log_dir);
        harden_children(&path, directory_dacl, file_dacl)?;
        let root = path.canonicalize().map_err(|err| path_error(&path, err))?;
        Ok(register_root(root, pinned, usage))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn wintun_lease_survives_restart_and_excludes_offline_roots() {
            let temp = tempfile::tempdir().unwrap();
            let base = temp.path().canonicalize().unwrap();
            let config = ServiceConfig::new(None, Some(base.join("custom"))).unwrap();
            let other = ServiceConfig::new(None, Some(base.join("offline"))).unwrap();
            let offline = pin_offline_profile(&other).unwrap();
            assert!(WintunLease::acquire_from(std::slice::from_ref(&offline.0)).is_err());
            let identity = WintunDevice {
                guid: "{AB}".into(),
                instance: r"SWD\WINTUN\1".into(),
            };
            {
                let service = prepare_machine_data(&config).unwrap();
                let roots = [service.0.clone(), offline.0.clone()];
                let mut lease = WintunLease::acquire_from(&roots).unwrap();
                assert!(!lease.owns(&identity));
                assert!(WintunLease::acquire_from(&roots).is_err());
                lease.persist(Some(identity.clone())).unwrap();
                assert!(config.data_dir.join(super::super::WINTUN_OWNER).is_file());
                assert!(!other.data_dir.join(super::super::WINTUN_OWNER).exists());
            }
            let restarted = prepare_machine_data(&config).unwrap();
            let roots = [restarted.0.clone()];
            let mut lease = WintunLease::acquire_from(&roots).unwrap();
            let mut observed = identity.clone();
            observed.guid.make_ascii_lowercase();
            assert!(lease.owns(&observed));
            observed.instance.push('2');
            assert!(!lease.owns(&observed));
            observed = identity.clone();
            observed.guid = "{CD}".into();
            assert!(!lease.owns(&observed));
            assert_eq!(lease.device(), Some(&identity));
            lease.persist(None).unwrap();
            drop(lease);
            assert!(
                WintunLease::acquire_from(&roots)
                    .unwrap()
                    .device()
                    .is_none()
            );
        }

        #[test]
        fn legacy_user_writable_and_null_dacls_require_offline_migration() {
            for sddl in [
                w!("D:(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FW;;;BU)"),
                w!("D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;WD;;;AU)"),
            ] {
                let descriptor = Descriptor::from_sddl(sddl).unwrap();
                let error = check_trusted_dacl(descriptor.dacl().unwrap()).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
                assert!(error.to_string().contains("migrate offline"));
            }
            assert!(check_trusted_dacl(std::ptr::null()).is_err());
        }

        #[test]
        fn trusted_only_inheritable_acl_can_be_normalized() {
            let descriptor =
                Descriptor::from_sddl(w!("D:(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")).unwrap();
            check_trusted_dacl(descriptor.dacl().unwrap()).unwrap();
        }

        #[test]
        fn directory_pin_allows_child_publication_but_blocks_renaming_the_pin() {
            use crate::native_files::move_windows;

            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("machine-state");
            let renamed = temp.path().join("renamed-state");
            // This uses the production DACL and requires an elevated Windows token.
            let directories = Descriptor::from_sddl(DIRECTORY_SDDL).unwrap();
            let files = Descriptor::from_sddl(FILE_SDDL).unwrap();
            create_directory(&root, &directories).unwrap();
            let (pin, _) = harden_object(
                &root,
                directories.dacl().unwrap(),
                files.dacl().unwrap(),
                true,
            )
            .unwrap();

            let staging = root.join(".miocube-create-test");
            fs::create_dir(&staging).unwrap();
            move_windows(&staging, &root.join("node"), false).unwrap();
            let error = move_windows(&root, &renamed, false).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(ERROR_SHARING_VIOLATION.0 as i32));

            drop(pin);
            move_windows(&root, &renamed, false).unwrap();
        }

        #[test]
        fn live_publication_protects_node_tree_and_credential_writes() {
            use crate::native_network::publish_new_directory;
            use crate::windows_service::config::machine_dpapi::{KeyPurpose, write_file};

            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap().join("machine-state");
            let config = ServiceConfig::new(None, Some(root.clone())).unwrap();
            // Keep the service's initial guard active throughout. Requires elevation.
            let _guard = prepare_machine_data(&config).unwrap();
            let directories = Descriptor::from_sddl(DIRECTORY_SDDL).unwrap();
            let files = Descriptor::from_sddl(FILE_SDDL).unwrap();
            let file_dacl = files.dacl().unwrap();
            let assert_protected = |path: &Path, dacl, directory| {
                let file = open_object(path, (FILE_READ_DATA | READ_CONTROL).0, directory).unwrap();
                assert!(
                    acl_matches(HANDLE(file.as_raw_handle()), dacl).unwrap(),
                    "expected the protected DACL on '{}'",
                    path.display()
                );
            };

            let staging = root.join(".miocube-create-test");
            drop(create_protected_directory(&staging).unwrap());
            crate::native_files::write_private(&staging.join("network.anchor"), b"test anchor")
                .unwrap();
            let node = root.join("node");
            publish_new_directory(&staging, &node, &root).unwrap();
            assert_protected(&node, directories.dacl().unwrap(), true);
            assert_protected(&node.join("network.anchor"), file_dacl, false);

            let key = node.join("node.key");
            for replace in [false, true] {
                write_file(&key, KeyPurpose::NodeKey, &[0x42; 32], replace).unwrap();
                assert_protected(&key, file_dacl, false);
            }
        }

        #[test]
        fn input_ledger_excludes_other_agents_and_reopens_without_truncating() {
            use std::io::{Read, Write};

            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("input.ledger");
            let mut first = open_input_ledger(&path).unwrap();
            first.write_all(b"held").unwrap();
            first.sync_all().unwrap();
            assert!(open_input_ledger(&path).is_err());
            drop(first);
            let mut bytes = Vec::new();
            open_input_ledger(&path)
                .unwrap()
                .read_to_end(&mut bytes)
                .unwrap();
            assert_eq!(bytes, b"held");
            fs::hard_link(&path, temp.path().join("alias")).unwrap();
            assert!(open_input_ledger(&path).is_err());
        }

        #[test]
        fn restart_checks_even_the_last_paused_manifest_segment() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap().join("machine-state");
            let config = ServiceConfig::new(None, Some(root.clone())).unwrap();
            let guard = prepare_machine_data(&config).unwrap();
            let manifest = root.join("node").join("paused");
            fs::create_dir_all(&manifest).unwrap();
            let pages = 30_000_usize.div_ceil(256);
            for page in 0..pages {
                drop(create_protected_file(&manifest.join(format!("{page}.segment"))).unwrap());
            }
            drop(guard);
            drop(prepare_machine_data(&config).unwrap());
            fs::hard_link(manifest.join("117.segment"), temp.path().join("alias")).unwrap();
            assert!(prepare_machine_data(&config).is_err());
        }

        #[test]
        fn scm_verification_normalizes_inherited_log_acl_without_delete_sharing() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap().join("machine-state");
            let config = ServiceConfig::new(None, Some(root)).unwrap();
            drop(prepare_machine_data(&config).unwrap());
            let path = config.logs_dir().join("runtime.log");
            // A service-created log initially inherits its trusted parent ACL.
            let inherited = Descriptor::from_sddl(w!("O:BAD:(A;;FA;;;SY)(A;;FA;;;BA)")).unwrap();
            drop(exclusive_file(&path, &inherited, FileMode::New).unwrap());
            let reader = OpenOptions::new()
                .read(true)
                .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
                .open(&path)
                .unwrap();
            let files = Descriptor::from_sddl(FILE_SDDL).unwrap();
            assert!(!acl_matches(HANDLE(reader.as_raw_handle()), files.dacl().unwrap()).unwrap());

            let _guard = prepare_machine_data(&config).unwrap();
            assert!(acl_matches(HANDLE(reader.as_raw_handle()), files.dacl().unwrap()).unwrap());
        }

        #[test]
        fn creates_and_sweeps_cli_staging_under_a_long_machine_state_path() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("a".repeat(150)).join("b".repeat(150));
            let config = ServiceConfig::new(None, Some(root.clone())).unwrap();
            let _guard = prepare_machine_data(&config).unwrap();
            let old = root.join(format!(".miocube-spool-{:032x}.tmp", 1));
            crate::native_files::write_private(&old, b"legacy upload").unwrap();

            let mut config = config;
            config.load_operator_sid().unwrap();
            assert!(!old.exists());
            assert!(root.join("cli-staging").is_dir());
        }

        #[test]
        fn machine_output_preflight_rejects_missing_descendants_and_respects_component_boundaries()
        {
            let root = resolve_existing_ancestors(&ServiceConfig::default_data_dir()).unwrap();
            let target = root.join("not-created").join("export.mio");
            assert!(reject_machine_state_output(&target).is_err());
            assert!(!target.exists());
            assert!(!path_is_in_tree(
                &root.with_file_name("MioCube-other"),
                &root
            ));
            assert!(path_is_in_tree(
                &root.with_file_name("mIoCuBe").join("node").join("new"),
                &root,
            ));
        }

        #[test]
        fn verification_handle_will_not_share_existing_file_write_access() {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("state");
            let _writer = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .unwrap();
            let error = open_object(&path, (FILE_READ_DATA | READ_CONTROL).0, false).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(ERROR_SHARING_VIOLATION.0 as i32));
        }
    }
}

/// A versioned, purpose-bound DPAPI envelope for Windows service key material.
/// Machine DPAPI does not enforce per-user access: persist only in the
/// protected machine state directory, never in shared storage or exports.
#[cfg(any(windows, test))]
pub mod machine_dpapi {
    use std::io;

    const MAGIC: &[u8; 4] = b"MCDP";
    const VERSION: u8 = 1;
    const HEADER_LEN: usize = MAGIC.len() + 2;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum KeyPurpose {
        NodeKey,
        AdmissionSecret,
        GenesisCredential,
    }

    impl KeyPurpose {
        fn label(self) -> &'static [u8] {
            match self {
                Self::NodeKey => b"MioCube/DPAPI/v1/node-key",
                Self::AdmissionSecret => b"MioCube/DPAPI/v1/admission-secret",
                Self::GenesisCredential => b"MioCube/DPAPI/v1/genesis-credential",
            }
        }
    }

    fn format_envelope(purpose: KeyPurpose, ciphertext: &[u8]) -> Vec<u8> {
        let label = purpose.label();
        let mut bytes = Vec::with_capacity(HEADER_LEN + label.len() + ciphertext.len());
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&[VERSION, label.len() as u8]);
        bytes.extend_from_slice(label);
        bytes.extend_from_slice(ciphertext);
        bytes
    }

    fn parse_envelope(purpose: KeyPurpose, bytes: &[u8]) -> io::Result<&[u8]> {
        let malformed =
            || io::Error::new(io::ErrorKind::InvalidData, "invalid MioCube DPAPI envelope");
        let Some((header, body)) = bytes.split_at_checked(HEADER_LEN) else {
            return Err(malformed());
        };
        if &header[..MAGIC.len()] != MAGIC || header[MAGIC.len()] != VERSION {
            return Err(malformed());
        }
        let (label, ciphertext) = body
            .split_at_checked(header[HEADER_LEN - 1] as usize)
            .ok_or_else(malformed)?;
        if label != purpose.label() || ciphertext.is_empty() {
            return Err(malformed());
        }
        Ok(ciphertext)
    }

    #[cfg(windows)]
    pub use win32::{protect, unprotect};

    #[cfg(windows)]
    pub(super) fn has_envelope(path: &std::path::Path) -> io::Result<bool> {
        use std::{fs, io::Read as _};

        match fs::symlink_metadata(path) {
            // Don't treat a raw 32-byte standalone node key that happens to
            // start with MCDP as a machine-state signal.
            Ok(metadata) if metadata.is_file() && metadata.len() > 32 => {}
            Ok(_) => return Ok(false),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err),
        }
        let mut prefix = [0; MAGIC.len()];
        fs::File::open(path)?.read_exact(&mut prefix)?;
        Ok(&prefix == MAGIC)
    }

    /// Reads one credential from the verified state tree. Exact-size legacy
    /// plaintext is replaced atomically; an envelope error is never a signal
    /// to retry as plaintext.
    #[cfg(windows)]
    pub(crate) fn read_file<const N: usize>(
        path: &std::path::Path,
        purpose: KeyPurpose,
    ) -> io::Result<zeroize::Zeroizing<[u8; N]>> {
        let stored = zeroize::Zeroizing::new(std::fs::read(path)?);
        let legacy = !stored.starts_with(MAGIC);
        let plaintext = if legacy {
            stored
        } else {
            unprotect(purpose, &stored)?
        };
        let mut bytes = zeroize::Zeroizing::new([0; N]);
        if plaintext.len() != N {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid Windows service credential length",
            ));
        }
        bytes.copy_from_slice(&plaintext);
        if legacy {
            write_file(path, purpose, &plaintext, true)?;
        }
        Ok(bytes)
    }

    /// The caller must have verified the state tree; DPAPI machine scope is not
    /// an access control boundary. Seal before the publisher creates its
    /// temporary file with the final service owner/DACL and renames it.
    #[cfg(windows)]
    pub(crate) fn write_file(
        path: &std::path::Path,
        purpose: KeyPurpose,
        bytes: &[u8],
        replace: bool,
    ) -> io::Result<()> {
        let sealed = protect(purpose, bytes)?;
        if replace {
            crate::native_files::write_private_atomic(path, &sealed)
        } else {
            crate::native_files::write_private_new_atomic(path, &sealed)
        }
    }

    #[cfg(windows)]
    mod win32 {
        use windows::{
            Win32::{
                Foundation::{HLOCAL, LocalFree},
                Security::Cryptography::{
                    CRYPT_INTEGER_BLOB, CRYPTPROTECT_LOCAL_MACHINE, CRYPTPROTECT_UI_FORBIDDEN,
                    CryptProtectData, CryptUnprotectData,
                },
            },
            core::PCWSTR,
        };
        use zeroize::{Zeroize, Zeroizing};

        use super::{KeyPurpose, format_envelope, io, parse_envelope};

        fn input(bytes: &[u8]) -> io::Result<CRYPT_INTEGER_BLOB> {
            Ok(CRYPT_INTEGER_BLOB {
                cbData: bytes
                    .len()
                    .try_into()
                    .map_err(|_| io::ErrorKind::InvalidInput)?,
                pbData: bytes.as_ptr().cast_mut(),
            })
        }

        #[derive(Default)]
        struct Output {
            blob: CRYPT_INTEGER_BLOB,
            plaintext: bool,
        }

        impl Output {
            fn bytes(&self) -> io::Result<&[u8]> {
                if self.blob.pbData.is_null() || self.blob.cbData == 0 {
                    return Err(io::Error::other("DPAPI returned no data"));
                }
                // SAFETY: on success, DPAPI returns a local allocation of cbData bytes.
                Ok(unsafe {
                    std::slice::from_raw_parts(self.blob.pbData, self.blob.cbData as usize)
                })
            }
        }

        impl Drop for Output {
            fn drop(&mut self) {
                if !self.blob.pbData.is_null() {
                    // SAFETY: the allocation belongs to this output and must be released with LocalFree.
                    unsafe {
                        if self.plaintext {
                            std::slice::from_raw_parts_mut(
                                self.blob.pbData,
                                self.blob.cbData as usize,
                            )
                            .zeroize();
                        }
                        let _ = LocalFree(Some(HLOCAL(self.blob.pbData.cast())));
                    }
                }
            }
        }

        /// Seals a copy of the input; the caller retains ownership of its original bytes.
        pub fn protect(purpose: KeyPurpose, plaintext: &[u8]) -> io::Result<Vec<u8>> {
            if plaintext.is_empty() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let plaintext = Zeroizing::new(plaintext.to_vec());
            let data = input(&plaintext)?;
            let entropy = input(purpose.label())?;
            let mut output = Output::default();
            // SAFETY: the inputs are read-only and live through the call, output is owned by Output.
            unsafe {
                CryptProtectData(
                    &data,
                    PCWSTR::null(),
                    Some(&entropy),
                    None,
                    None,
                    CRYPTPROTECT_LOCAL_MACHINE | CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output.blob,
                )
            }
            .map_err(io::Error::other)?;
            Ok(format_envelope(purpose, output.bytes()?))
        }

        /// Opens a protected value for one purpose, returning memory that zeroizes on drop.
        pub fn unprotect(purpose: KeyPurpose, envelope: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
            let data = input(parse_envelope(purpose, envelope)?)?;
            let entropy = input(purpose.label())?;
            let mut output = Output {
                plaintext: true,
                ..Default::default()
            };
            // SAFETY: the inputs are read-only and live through the call, output is owned by Output.
            unsafe {
                CryptUnprotectData(
                    &data,
                    None,
                    Some(&entropy),
                    None,
                    None,
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output.blob,
                )
            }
            .map_err(io::Error::other)?;
            Ok(Zeroizing::new(output.bytes()?.to_vec()))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn dpapi_envelope_has_stable_versioned_format() {
            let purpose = KeyPurpose::NodeKey;
            let ciphertext = b"sealed";
            let envelope = format_envelope(purpose, ciphertext);
            assert_eq!(
                envelope.as_slice(),
                b"MCDP\x01\x19MioCube/DPAPI/v1/node-keysealed"
            );
            assert_eq!(parse_envelope(purpose, &envelope).unwrap(), ciphertext);
        }

        #[test]
        fn dpapi_envelope_rejects_wrong_purpose() {
            let envelope = format_envelope(KeyPurpose::GenesisCredential, b"sealed");
            assert!(parse_envelope(KeyPurpose::AdmissionSecret, &envelope).is_err());
        }

        #[test]
        fn dpapi_envelope_rejects_malformed_headers() {
            let purpose = KeyPurpose::NodeKey;
            let mut envelope = format_envelope(purpose, b"sealed");
            for len in 0..=HEADER_LEN + purpose.label().len() {
                assert!(parse_envelope(purpose, &envelope[..len]).is_err());
            }
            envelope[0] = b'X';
            assert!(parse_envelope(purpose, &envelope).is_err());
            envelope[0] = MAGIC[0];
            envelope[MAGIC.len()] = VERSION + 1;
            assert!(parse_envelope(purpose, &envelope).is_err());
            envelope[MAGIC.len()] = VERSION;
            envelope[HEADER_LEN - 1] = 255;
            assert!(parse_envelope(purpose, &envelope).is_err());
        }

        #[cfg(windows)]
        #[test]
        fn machine_dpapi_round_trips_and_rejects_relabelled_ciphertext() {
            let purpose = KeyPurpose::NodeKey;
            let envelope = protect(purpose, b"test key").unwrap();
            assert_eq!(
                unprotect(purpose, &envelope).unwrap().as_slice(),
                b"test key"
            );

            let other = KeyPurpose::AdmissionSecret;
            let relabelled = format_envelope(other, parse_envelope(purpose, &envelope).unwrap());
            assert!(unprotect(other, &relabelled).is_err());
        }

        #[cfg(windows)]
        #[test]
        fn service_files_migrate_plaintext_once_and_reject_invalid_envelopes() {
            let dir = tempfile::tempdir().unwrap();
            for (purpose, plaintext) in [
                (KeyPurpose::NodeKey, [0x81; 32]),
                (KeyPurpose::AdmissionSecret, [0x24; 32]),
            ] {
                let path = dir.path().join(format!("{purpose:?}"));
                std::fs::write(&path, plaintext).unwrap();
                assert_eq!(*read_file::<32>(&path, purpose).unwrap(), plaintext);
                let sealed = std::fs::read(&path).unwrap();
                assert!(sealed.starts_with(MAGIC));
                assert_eq!(*read_file::<32>(&path, purpose).unwrap(), plaintext);
                assert_eq!(std::fs::read(&path).unwrap(), sealed);
                assert!(read_file::<32>(&path, KeyPurpose::GenesisCredential).is_err());
                assert_eq!(std::fs::read(&path).unwrap(), sealed);
            }

            let path = dir.path().join("genesis");
            let purpose = KeyPurpose::GenesisCredential;
            write_file(&path, purpose, &[0x42; 64], false).unwrap();
            assert_eq!(*read_file::<64>(&path, purpose).unwrap(), [0x42; 64]);
            let mut malformed = [0; 64];
            malformed[..MAGIC.len()].copy_from_slice(MAGIC);
            std::fs::write(&path, malformed).unwrap();
            assert!(read_file::<64>(&path, purpose).is_err());
            assert_eq!(std::fs::read(path).unwrap(), malformed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_service_config_json_defaults_to_no_operator() {
        let legacy = r#"{"service_name":"ExistingHost","data_dir":"C:/MioCube"}"#;
        let mut config: ServiceConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(config.service_name, "ExistingHost");
        assert_eq!(config.data_dir, PathBuf::from("C:/MioCube"));
        assert_eq!(config.operator_sid, None);

        config.operator_sid = Some("S-1-5-21-1-2-3-1001".to_owned());
        let encoded = serde_json::to_string(&config).unwrap();
        assert_eq!(
            serde_json::from_str::<ServiceConfig>(&encoded).unwrap(),
            config
        );
    }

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

        assert_eq!(
            default_cfg.pipe_name(PipeRole::Cli),
            r"\\.\pipe\MioCube.Cli.MioCubeHostService"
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
        assert!(custom.matches_service("miocubee2e_01"));
        assert!(!custom.matches_service(DEFAULT_SERVICE_NAME));
        assert!(!custom.matches_service(""));
        assert_eq!(
            custom.agent_pipe_name(),
            r"\\.\pipe\MioCube.Agent.MioCubeE2E_01"
        );
        assert_eq!(
            custom.user_pipe_name(),
            r"\\.\pipe\MioCube.User.MioCubeE2E_01"
        );
        assert_eq!(
            custom.logs_dir(),
            PathBuf::from(r"C:\Temp\miocube-e2e").join("logs")
        );
    }

    #[test]
    fn formats_desktop_agent_command_with_spaces_quoted() {
        let cfg = ServiceConfig::new(
            Some("MioCubeTest".to_owned()),
            Some(PathBuf::from(r"C:\Program Files\MioCube Data")),
        )
        .unwrap();
        let exe = Path::new(r"C:\Program Files\MioCube\MioCube-Onboarding.exe");
        assert_eq!(
            cfg.desktop_agent_command_line(exe),
            r#""C:\Program Files\MioCube\MioCube-Onboarding.exe" --desktop-agent --service-name MioCubeTest --data-dir "C:\Program Files\MioCube Data""#
        );
    }

    #[test]
    fn resolves_live_operator_without_reviving_a_cleared_or_corrupt_record() {
        use EffectiveOperator::*;
        let dir = tempfile::tempdir().unwrap();
        let resolve = || resolve_effective_operator_sid(dir.path());
        let mut cfg = ServiceConfig::new(None, Some(dir.path().into())).unwrap();
        assert_eq!(resolve().unwrap(), ConfigFallback(None));
        cfg.operator_sid = Some("S-1-5-21-1-2-3-1001".into());
        std::fs::write(cfg.settings_path(), serde_json::to_vec(&cfg).unwrap()).unwrap();
        assert_eq!(resolve().unwrap(), ConfigFallback(cfg.operator_sid.clone()));
        let record = dir.path().join("localapi-operator.json");
        std::fs::write(&record, br#""S-1-5-21-1-2-3-1002""#).unwrap();
        assert_eq!(resolve().unwrap(), Delegated("S-1-5-21-1-2-3-1002".into()));
        std::fs::write(&record, b"null").unwrap();
        assert_eq!(resolve().unwrap(), ExplicitlyCleared);
        std::fs::write(&record, br#""not-a-sid""#).unwrap();
        assert!(resolve().is_err());
        std::fs::write(&record, b"{").unwrap();
        assert!(resolve().is_err());
        std::fs::remove_file(record).unwrap();
        std::fs::write(cfg.settings_path(), b"{").unwrap();
        assert!(resolve().is_err());
    }

    #[test]
    fn validates_production_install_path_against_admin_allowlist() {
        let allowed = vec![
            ("ProgramFiles", PathBuf::from(r"C:\Program Files")),
            (
                "ProgramFiles(x86)",
                PathBuf::from(r"C:\Program Files (x86)"),
            ),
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

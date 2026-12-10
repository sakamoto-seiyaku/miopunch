//! Service mode, machine data directory, and deterministic pipe naming.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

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
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ServiceConfig {
    pub service_name: String,
    pub data_dir: PathBuf,
    /// Optional SID allowed to perform daily CLI writes from the active console logon.
    #[serde(default)]
    pub operator_sid: Option<String>,
}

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

    /// Deterministic local Named Pipe path for the separate console CLI.
    pub fn cli_pipe_name(&self) -> String {
        format!(
            r"\\.\pipe\MioCube.Cli.{}",
            sanitize_pipe_component(&self.service_name)
        )
    }

    /// Returns the deterministic pipe name for the given [`PipeRole`].
    pub fn pipe_name(&self, role: PipeRole) -> String {
        match role {
            PipeRole::Agent => self.agent_pipe_name(),
            PipeRole::Cli => self.cli_pipe_name(),
            PipeRole::UserCompanion
            | PipeRole::UserViewer
            | PipeRole::UserCollab
            | PipeRole::UserFileData => self.user_pipe_name(),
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

    /// Only persisted operator policy is loaded. SCM arguments still choose
    /// the service name and state directory. Call after securing machine state.
    #[cfg(windows)]
    pub(crate) fn load_operator_sid(&mut self) -> Result<(), String> {
        let path = self.settings_path();
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(format!("cannot read '{}': {err}", path.display())),
        };
        let settings: Self = serde_json::from_slice(&bytes)
            .map_err(|err| format!("invalid service settings in '{}': {err}", path.display()))?;
        self.operator_sid = settings.operator_sid;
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

#[cfg(windows)]
pub(crate) use machine_data::{is_protected_machine_path, prepare_machine_data};

#[cfg(windows)]
mod machine_data {
    use std::{
        ffi::c_void,
        fs::{self, File, OpenOptions},
        io,
        os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
        path::{Component, Path, PathBuf, Prefix},
        sync::Mutex,
    };

    use windows::{
        Win32::{
            Foundation::{ERROR_ALREADY_EXISTS, ERROR_SHARING_VIOLATION, HANDLE, HLOCAL, LocalFree},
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
                FILE_SHARE_READ, GetFileInformationByHandle, READ_CONTROL,
            },
            System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, MAXIMUM_ALLOWED},
        },
        core::{BOOL, PCWSTR, w},
    };

    use super::ServiceConfig;

    // Do not inherit the installer's token-default owner; an individual owner
    // could retain permission to rewrite the DACL without an elevated token.
    const DIRECTORY_SDDL: PCWSTR = w!("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
    const FILE_SDDL: PCWSTR = w!("D:P(A;;FA;;;SY)(A;;FA;;;BA)");

    static PROTECTED_ROOTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    pub(crate) struct MachineDataGuard {
        root: PathBuf,
        _pins: Vec<File>,
    }

    impl Drop for MachineDataGuard {
        fn drop(&mut self) {
            let mut roots = PROTECTED_ROOTS.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(index) = roots.iter().position(|root| root == &self.root) {
                roots.swap_remove(index);
            }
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
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .canonicalize()?;
        Ok(roots.iter().any(|root| parent.starts_with(root)))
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
        let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0.0,
            bInheritHandle: false.into(),
        };
        // SAFETY: path is NUL-terminated and the descriptor lives through the call.
        match unsafe { CreateDirectoryW(PCWSTR(path.as_ptr()), Some(&attributes)) } {
            Ok(()) => Ok(()),
            Err(err) if err.code() == ERROR_ALREADY_EXISTS.to_hresult() => Ok(()),
            Err(err) => Err(win32_error(err)),
        }
    }

    fn open_object(path: &Path, access: u32) -> io::Result<File> {
        OpenOptions::new()
            .access_mode(access)
            // Pin objects for verification without sharing writes or renames.
            .share_mode(FILE_SHARE_READ.0)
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
        // Metadata-only access does not make the share mode block renames.
        let read_access = (FILE_READ_DATA | FILE_READ_ATTRIBUTES | READ_CONTROL).0;
        let pin = open_object(path, read_access)?;
        let directory = object_is_dir(&pin)?;
        if require_directory && !directory {
            return Err(io::Error::other("expected a directory"));
        }
        let expected = if directory { directories } else { files };
        if acl_matches(HANDLE(pin.as_raw_handle()), expected)? {
            return Ok((pin, directory));
        }

        // Only a trusted-only DACL can reach this point. Restrict the
        // maximum-access handle to normalization itself. It may have
        // DELETE access, which would otherwise obstruct a later install/update.
        drop(pin);
        {
            let repair = open_object(path, MAXIMUM_ALLOWED)?;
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

        let pin = open_object(path, read_access)?;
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
            let path = entry.map_err(|err| path_error(root, err))?.path();
            let (_pin, directory) = harden_object(&path, directories, files, false)
                .map_err(|err| path_error(&path, err))?;
            if directory {
                harden_children(&path, directories, files)?;
            }
        }
        Ok(())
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
            let handle = match open_object(&path, (FILE_READ_DATA | FILE_READ_ATTRIBUTES).0) {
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
        PROTECTED_ROOTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(root.clone());
        Ok(MachineDataGuard { root, _pins: pinned })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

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
            let descriptor = Descriptor::from_sddl(w!("D:(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"))
                .unwrap();
            check_trusted_dacl(descriptor.dacl().unwrap()).unwrap();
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
            let error = open_object(&path, (FILE_READ_DATA | READ_CONTROL).0).unwrap_err();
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
    /// an access control boundary. Seal before the file publisher opens a temp.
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

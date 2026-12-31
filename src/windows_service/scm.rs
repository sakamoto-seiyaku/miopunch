//! Windows SCM lifecycle, registry policy/autostart setup, Session N `SYSTEM`
//! Desktop agent spawning (with kill-on-close Job Object ownership),
//! `SendSAS(FALSE)`, and hardened T1 service/agent runtime loops.

use std::{
    ffi::{OsString, c_void},
    fs, io,
    os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use miocube_types::host_ipc::{LocalApiAccessTier, LocalApiHostMode};
use tokio::{net::windows::named_pipe::NamedPipeServer, sync::mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_CALL_NOT_IMPLEMENTED, ERROR_FILE_NOT_FOUND,
            ERROR_INSUFFICIENT_BUFFER, ERROR_SERVICE_CANNOT_ACCEPT_CTRL,
            ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_NOT_ACTIVE, ERROR_SERVICE_SPECIFIC_ERROR,
            ERROR_SHARING_VIOLATION, ERROR_SUCCESS, FreeLibrary, HANDLE, HLOCAL, LocalFree,
            NO_ERROR, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Security::{
            ACCESS_ALLOWED_ACE, ACE_HEADER, ACL,
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                EXPLICIT_ACCESS_W, GRANT_ACCESS, SDDL_REVISION_1, SetEntriesInAclW, TRUSTEE_IS_SID,
                TRUSTEE_IS_WELL_KNOWN_GROUP, TRUSTEE_W,
            },
            CreateWellKnownSid, DACL_SECURITY_INFORMATION, DuplicateTokenEx, GetAce,
            GetSecurityDescriptorDacl, GetTokenInformation, INHERIT_ONLY_ACE,
            InitializeSecurityDescriptor, IsWellKnownSid, NO_INHERITANCE, PSECURITY_DESCRIPTOR,
            PSID, RevertToSelf, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE,
            SecurityImpersonation, SetSecurityDescriptorDacl, SetTokenInformation,
            TOKEN_ACCESS_MASK, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER, TokenElevation,
            TokenPrimary, TokenSessionId, TokenUser, WinAuthenticatedUserSid,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_APPEND_DATA, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_FIRST_PIPE_INSTANCE,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, FILE_WRITE_DATA, OPEN_ALWAYS, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
            READ_CONTROL, WRITE_DAC,
        },
        System::{
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
            LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
            Pipes::{
                CreateNamedPipeW, GetNamedPipeClientProcessId, ImpersonateNamedPipeClient,
                PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
                PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
            },
            Registry::{
                HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE,
                REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RegCloseKey,
                RegCreateKeyExW, RegDeleteKeyValueW, RegDeleteKeyW, RegOpenKeyExW,
                RegQueryValueExW, RegSetValueExW,
            },
            RemoteDesktop::{
                ProcessIdToSessionId, WTSGetActiveConsoleSessionId, WTSSESSION_NOTIFICATION,
            },
            Services::{
                ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
                CreateServiceW, OpenSCManagerW, OpenServiceW, QUERY_SERVICE_CONFIGW,
                QueryServiceConfig2W, QueryServiceConfigW, QueryServiceObjectSecurity,
                QueryServiceStatus, QueryServiceStatusEx, RegisterServiceCtrlHandlerExW, SC_ACTION,
                SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_ALL_ACCESS, SC_MANAGER_CONNECT,
                SC_STATUS_PROCESS_INFO, SERVICE_ACCEPT_POWEREVENT, SERVICE_ACCEPT_SESSIONCHANGE,
                SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS,
                SERVICE_AUTO_START, SERVICE_CONFIG_FAILURE_ACTIONS,
                SERVICE_CONFIG_FAILURE_ACTIONS_FLAG, SERVICE_CONTROL_INTERROGATE,
                SERVICE_CONTROL_POWEREVENT, SERVICE_CONTROL_SESSIONCHANGE,
                SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_DEMAND_START,
                SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONS_FLAG, SERVICE_FAILURE_ACTIONSW,
                SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS,
                SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STATUS_PROCESS,
                SERVICE_STOP, SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW,
                SERVICE_WIN32_OWN_PROCESS, SetServiceObjectSecurity, SetServiceStatus,
                StartServiceCtrlDispatcherW,
            },
            StationsAndDesktops::{
                CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, OpenInputDesktop,
            },
            SystemServices::{
                ACCESS_ALLOWED_ACE_TYPE, MAXIMUM_ALLOWED, SECURITY_DESCRIPTOR_REVISION,
            },
            Threading::{
                CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateMutexW,
                CreateProcessAsUserW, GetCurrentProcess, GetCurrentThread, GetExitCodeProcess,
                INFINITE, OpenProcessToken, OpenThreadToken, PROCESS_INFORMATION, ResumeThread,
                STARTUPINFOW, TerminateProcess, WaitForSingleObject,
            },
        },
        UI::{
            Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify, ShellExecuteW},
            WindowsAndMessaging::{
                SW_HIDE, WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT, WTS_SESSION_LOCK,
                WTS_SESSION_LOGOFF, WTS_SESSION_LOGON, WTS_SESSION_UNLOCK,
            },
        },
    },
    core::{BOOL, PCWSTR, PWSTR, s, w},
};

use super::{
    agent_bridge::{
        AgentBridgeHub, ServiceSasDispatcher, run_companion_pid_sync, unattended_open_retry_delay,
    },
    agent_worker::{AgentBridgeConfig, WindowsAgentBackend, run_agent_bridge_session},
    config::{
        MachineDataGuard, ServiceConfig,
        install_plan::{
            DataDirectory, InstallExecutor, InstallInventory, InstallOperation, InstallOutcome,
            InstallScope, InstallStep, InstallationSpec, MachineInventory, ServiceInventory,
            ServiceState, ShellField, UserInventory, plan_restore_registration, release::HOST,
        },
        prepare_machine_data, strip_verbatim_prefix, validate_production_install_path,
        validate_service_name, win32_wide_path,
    },
    ipc::{
        ControlMessage, FrameReader, HANDSHAKE_TIMEOUT, HardenedPipeListener, IpcError, PipeRole,
        WRITE_TIMEOUT, complete_agent_server_handshake, connect_named_pipe_with_retry,
        decode_win32_error_from_hresult, validate_cli_pipe_client,
    },
    leases::LeaseRegistry,
    supervisor::{
        AgentAdmission, AgentEvent, AgentIdentity, AgentPlatform, SessionSupervisor,
        SupervisorEvent, normalize_console_session,
    },
    user_bridge::{ServiceLinkLog, ServiceNodeHost, UserBridgeHub},
};
use crate::{
    local_api::{LocalApiConnectionContext, LocalApiServer},
    native_client::LinkLog,
};

const DELETE_RIGHT: u32 = 0x0001_0000;
const UNINSTALL_STOP_TIMEOUT: Duration = Duration::from_secs(15);
const UNINSTALL_STOP_POLL: Duration = Duration::from_millis(150);
const AGENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const AGENT_TERMINATE_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const SERVICE_SPECIFIC_FATAL_EXIT_CODE: u32 = 1;
const POLICY_SYSTEM_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";
const SOFTWARE_SAS_VALUE: &str = "SoftwareSASGeneration";
const RUN_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE_NAME: &str = "MioCube";

type ServiceRuntimeFn = Box<
    dyn FnOnce(
            ServiceConfig,
            mpsc::UnboundedReceiver<SupervisorEvent>,
            ServiceStatusReporter,
        ) -> Result<(), String>
        + Send,
>;

/// Cloneable SCM status reporter passed to the service runtime so
/// `SERVICE_RUNNING` is published only after all local IPC listeners bind and
/// `SERVICE_STOP_PENDING` publishes incrementing `dwCheckPoint` values during
/// agent teardown.
#[derive(Clone)]
pub struct ServiceStatusReporter {
    status_handle: SERVICE_STATUS_HANDLE,
    checkpoint: Arc<AtomicU32>,
}

// SAFETY: `SERVICE_STATUS_HANDLE` is an opaque SCM token safe to pass to `SetServiceStatus`
// from any thread during the service lifetime.
unsafe impl Send for ServiceStatusReporter {}
unsafe impl Sync for ServiceStatusReporter {}

impl ServiceStatusReporter {
    fn new(status_handle: SERVICE_STATUS_HANDLE) -> Self {
        Self {
            status_handle,
            checkpoint: Arc::new(AtomicU32::new(1)),
        }
    }

    pub fn report_start_pending(&self, wait_hint_ms: u32) {
        let cp = self.checkpoint.fetch_add(1, Ordering::Relaxed);
        report_service_status(
            self.status_handle,
            SERVICE_START_PENDING,
            0,
            NO_ERROR.0,
            0,
            cp,
            wait_hint_ms,
        );
    }

    pub fn report_running(&self) {
        let accepted = SERVICE_ACCEPT_STOP
            | SERVICE_ACCEPT_SHUTDOWN
            | SERVICE_ACCEPT_SESSIONCHANGE
            | SERVICE_ACCEPT_POWEREVENT;
        report_service_status(
            self.status_handle,
            SERVICE_RUNNING,
            accepted,
            NO_ERROR.0,
            0,
            0,
            0,
        );
    }

    pub fn report_stop_pending(&self, wait_hint_ms: u32) {
        let cp = self.checkpoint.fetch_add(1, Ordering::Relaxed);
        report_service_status(
            self.status_handle,
            SERVICE_STOP_PENDING,
            0,
            NO_ERROR.0,
            0,
            cp,
            wait_hint_ms,
        );
    }

    fn report_stopped(&self, ok: bool) {
        let (win32_code, specific_code) = if ok {
            (NO_ERROR.0, 0)
        } else {
            (
                ERROR_SERVICE_SPECIFIC_ERROR.0,
                SERVICE_SPECIFIC_FATAL_EXIT_CODE,
            )
        };
        report_service_status(
            self.status_handle,
            SERVICE_STOPPED,
            0,
            win32_code,
            specific_code,
            0,
            0,
        );
    }
}

struct ServiceBootstrap {
    config: ServiceConfig,
    runtime_fn: ServiceRuntimeFn,
    result_tx: std::sync::mpsc::Sender<Result<(), String>>,
}

struct HandlerState {
    reporter: ServiceStatusReporter,
    event_tx: mpsc::UnboundedSender<SupervisorEvent>,
}

static SERVICE_BOOTSTRAP: Mutex<Option<ServiceBootstrap>> = Mutex::new(None);
static ACTIVE_HANDLER: Mutex<Option<Arc<HandlerState>>> = Mutex::new(None);

struct ScHandleGuard(SC_HANDLE);

impl Drop for ScHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an open SCM or service handle owned exclusively by this guard.
            unsafe {
                let _ = CloseServiceHandle(self.0);
            }
        }
    }
}

struct LocalFreeGuard(HLOCAL);

impl Drop for LocalFreeGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: this guard owns the allocation returned by Win32.
            unsafe {
                let _ = LocalFree(Some(self.0));
            }
        }
    }
}

struct HandleGuard(HANDLE);

// SAFETY: Win32 kernel object handles (process/token/job handles) are thread-safe to
// transfer across threads and close once when the last owner drops.
unsafe impl Send for HandleGuard {}
unsafe impl Sync for HandleGuard {}

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is a valid kernel handle owned exclusively by this guard.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an open HKEY owned exclusively by this guard.
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

/// Handle and metadata for a Session N `SYSTEM` Desktop agent process spawned
/// by the Host service. Retains the original Win32 process handle so the
/// supervisor never reopens a process by recycled PID.
pub struct SpawnedAgentProcess {
    pub pid: u32,
    pub session_id: u32,
    pub started_at: Instant,
    handle: Arc<HandleGuard>,
}

impl SpawnedAgentProcess {
    /// Blocks until the agent process exits and returns its Win32 exit code.
    pub fn wait_for_exit(self) -> (u32, Duration) {
        if let Err(err) = self.wait_for_signal() {
            warn!(%err, "could not confirm Desktop agent exit");
        }
        let mut exit_code = 0;
        // SAFETY: self retains the original handle and exit_code is writable.
        unsafe {
            let _ = GetExitCodeProcess(self.handle.0, &mut exit_code);
        }
        (exit_code, self.started_at.elapsed())
    }

    fn wait_for_signal(&self) -> Result<Duration, String> {
        // SAFETY: self retains the original process handle throughout the wait.
        let wait = unsafe { WaitForSingleObject(self.handle.0, INFINITE) };
        if wait != WAIT_OBJECT_0 {
            return Err(format!(
                "Desktop agent wait failed for pid={} (0x{:08x}): {}",
                self.pid,
                wait.0,
                io::Error::last_os_error()
            ));
        }
        Ok(self.started_at.elapsed())
    }
}

struct TrackedAgent {
    process: AgentProcess,
    /// Windows pins a Job Object to the session of its first assigned process.
    /// Each generation therefore needs its own kill-on-close job.
    job: HandleGuard,
}

fn encode_wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

const MAX_LOG_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_LOG_FILES_PER_CATEGORY: usize = 5;
const MAX_TOTAL_LOG_DIR_BYTES: u64 = 48 * 1024 * 1024;
const LOG_MAINTENANCE_INTERVAL: Duration = Duration::from_secs(30);
const LOG_PRUNE_EVERY_N_TICKS: u64 = 10;

static RUNTIME_LOG_LOCK: Mutex<()> = Mutex::new(());
static LOG_ROTATION_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LogCategory {
    Link,
    ServiceRuntime,
    Panic,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct LogRetentionPolicy {
    max_file_bytes: u64,
    max_files_per_category: usize,
    max_total_bytes: u64,
}

const DEFAULT_LOG_RETENTION: LogRetentionPolicy = LogRetentionPolicy {
    max_file_bytes: MAX_LOG_FILE_BYTES,
    max_files_per_category: MAX_LOG_FILES_PER_CATEGORY,
    max_total_bytes: MAX_TOTAL_LOG_DIR_BYTES,
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct LogPruneReport {
    removed_files: usize,
    remaining_files: usize,
    remaining_bytes: u64,
}

#[derive(Clone, Debug)]
struct ManagedLogEntry {
    path: PathBuf,
    name: String,
    size: u64,
    modified: SystemTime,
    is_active: bool,
    locked: bool,
}

fn classify_log_file(name: &str) -> Option<LogCategory> {
    if !name.ends_with(".log") {
        return None;
    }
    if name.starts_with("link-") {
        Some(LogCategory::Link)
    } else if name.starts_with("service-runtime-") {
        Some(LogCategory::ServiceRuntime)
    } else if name.starts_with("panic-") {
        Some(LogCategory::Panic)
    } else {
        None
    }
}

fn log_file_exceeds(path: &Path, limit: u64) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.file_type().is_file() && meta.len() >= limit)
}

fn rotated_archive_path(logs_dir: &Path, active_path: &Path) -> Option<PathBuf> {
    let file_name = active_path.file_name()?.to_str()?;
    let stem = file_name.strip_suffix(".log")?;
    let millis = SystemTime::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_millis();
    let seq = LOG_ROTATION_SEQ.fetch_add(1, Ordering::Relaxed);
    Some(logs_dir.join(format!("{stem}-rot-{millis}-{seq}.log")))
}

fn prune_logs_dir(
    logs_dir: &Path,
    active_paths: &[&Path],
    policy: LogRetentionPolicy,
) -> LogPruneReport {
    let Ok(entries) = fs::read_dir(logs_dir) else {
        return LogPruneReport::default();
    };

    let mut link_files = Vec::new();
    let mut runtime_files = Vec::new();
    let mut panic_files = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(category) = classify_log_file(name) else {
            continue;
        };
        let is_active = active_paths.iter().any(|active| {
            *active == path.as_path()
                || active
                    .file_name()
                    .is_some_and(|active_name| active_name == file_name.as_os_str())
        });
        let item = ManagedLogEntry {
            path,
            name: name.to_owned(),
            size: meta.len(),
            modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            is_active,
            locked: false,
        };
        match category {
            LogCategory::Link => link_files.push(item),
            LogCategory::ServiceRuntime => runtime_files.push(item),
            LogCategory::Panic => panic_files.push(item),
        }
    }

    let mut removed_files = 0usize;
    let mut surviving = Vec::new();
    for mut group in [link_files, runtime_files, panic_files] {
        group.sort_by(|a, b| {
            b.is_active
                .cmp(&a.is_active)
                .then_with(|| b.modified.cmp(&a.modified))
                .then_with(|| b.name.cmp(&a.name))
        });
        for (idx, mut item) in group.into_iter().enumerate() {
            if idx >= policy.max_files_per_category && !item.is_active {
                match fs::remove_file(&item.path) {
                    Ok(()) => {
                        removed_files += 1;
                        continue;
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        removed_files += 1;
                        continue;
                    }
                    Err(err) => {
                        warn!(path = %item.path.display(), %err, "could not prune aged service log");
                        item.locked = true;
                    }
                }
            }
            surviving.push(item);
        }
    }

    let mut remaining_bytes: u64 = surviving.iter().map(|item| item.size).sum();
    while remaining_bytes > policy.max_total_bytes {
        let victim = surviving
            .iter()
            .enumerate()
            .filter(|(_, item)| !item.is_active && !item.locked)
            .min_by(|(_, a), (_, b)| a.modified.cmp(&b.modified).then_with(|| a.name.cmp(&b.name)))
            .map(|(idx, _)| idx);
        let Some(idx) = victim else {
            break;
        };
        let path = surviving[idx].path.clone();
        match fs::remove_file(&path) {
            Ok(()) => {
                let removed = surviving.swap_remove(idx);
                remaining_bytes = remaining_bytes.saturating_sub(removed.size);
                removed_files += 1;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let removed = surviving.swap_remove(idx);
                remaining_bytes = remaining_bytes.saturating_sub(removed.size);
                removed_files += 1;
            }
            Err(err) => {
                warn!(path = %path.display(), %err, "could not prune oversized service log");
                surviving[idx].locked = true;
            }
        }
    }

    LogPruneReport {
        removed_files,
        remaining_files: surviving.len(),
        remaining_bytes,
    }
}

fn truncate_runtime_log(path: &Path) -> std::io::Result<()> {
    let wide = win32_wide_path(path)?;
    // SAFETY: `wide` is NUL-terminated; `FILE_FLAG_OPEN_REPARSE_POINT` prevents
    // following symlinks when truncating an in-use runtime log in place.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_WRITE_DATA.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .map_err(std::io::Error::other)?;
    let file = unsafe { fs::File::from_raw_handle(handle.0) };
    file.set_len(0)
}

fn rotate_runtime_log_if_needed(
    logs_dir: &Path,
    path: &Path,
    policy: LogRetentionPolicy,
) -> bool {
    if !log_file_exceeds(path, policy.max_file_bytes) {
        return false;
    }
    let renamed = rotated_archive_path(logs_dir, path)
        .is_some_and(|archive| fs::rename(path, &archive).is_ok());
    if !renamed && let Err(err) = truncate_runtime_log(path) {
        warn!(path = %path.display(), %err, "could not rotate or truncate oversized service runtime log");
        return false;
    }
    true
}

fn append_durable_service_log(logs_dir: &Path, level: &str, message: &str) {
    use std::io::Write;

    let _guard = RUNTIME_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let millis = SystemTime::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_millis();
    let path = logs_dir.join(format!("service-runtime-{}.log", std::process::id()));
    let rotated = rotate_runtime_log_if_needed(logs_dir, &path, DEFAULT_LOG_RETENTION);
    let line = format!(
        "[ts={millis} pid={} level={level}] {message}\n",
        std::process::id()
    );
    if let Err(error) = open_runtime_log(&path).and_then(|mut file| file.write_all(line.as_bytes()))
    {
        warn!(path = %path.display(), %error, "could not append service runtime log");
    }
    if rotated {
        let _ = prune_logs_dir(logs_dir, &[path.as_path()], DEFAULT_LOG_RETENTION);
    }
}

fn open_runtime_log(path: &Path) -> std::io::Result<fs::File> {
    let path = win32_wide_path(path)?;
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // Match the machine-state verifier's protected regular-file ACL. Publish
    // it at creation, not after a reader has already opened the new file.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!("O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)"),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    }
    .map_err(std::io::Error::other)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    // SAFETY: path is NUL terminated; the security attributes borrow a live
    // descriptor for the duration of CreateFileW. The returned handle is owned.
    let handle = unsafe {
        let handle = CreateFileW(
            PCWSTR(path.as_ptr()),
            FILE_APPEND_DATA.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            Some(&attributes),
            OPEN_ALWAYS,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        );
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        handle
    }
    .map_err(std::io::Error::other)?;
    Ok(unsafe { fs::File::from_raw_handle(handle.0) })
}

fn report_machine_state_failure(configured_root: &Path, error: &str) {
    use windows_sys::Win32::Foundation::HANDLE;

    // EventLog is not a manifest feature for this binary. Use its stable
    // advapi32 ABI directly so this also links on standalone Windows GNU.
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegisterEventSourceW(server: *const u16, source: *const u16) -> HANDLE;
        fn ReportEventW(
            source: HANDLE,
            kind: u16,
            category: u16,
            event_id: u32,
            sid: *mut c_void,
            string_count: u16,
            data_size: u32,
            strings: *const *const u16,
            data: *const c_void,
        ) -> i32;
        fn DeregisterEventSource(source: HANDLE) -> i32;
    }

    // prepare_machine_data currently returns a formatted diagnostic, not a
    // typed error. Extract only its structured path/code, never its free text.
    let parsed = [
        "cannot verify service state at '",
        "cannot secure service state at '",
    ]
    .into_iter()
    .find_map(|prefix| error.strip_prefix(prefix)?.split_once("': "));
    let path = parsed.map_or_else(
        || configured_root.to_string_lossy(),
        |(path, _)| path.into(),
    );
    let path: String = path
        .chars()
        .take(8192)
        .map(|ch| if ch.is_control() { '�' } else { ch })
        .collect();
    let code = if error.starts_with("cannot verify service state at '") {
        // This is the verifier's dedicated ERROR_SHARING_VIOLATION message.
        Some(ERROR_SHARING_VIOLATION.0)
    } else {
        parsed.and_then(|(_, detail)| {
            detail
                .strip_suffix(')')?
                .rsplit_once(" (os error ")?
                .1
                .parse::<u32>()
                .ok()
        })
    };
    let record = format!(
        "operation=verify_machine_state path={path} win32_error={}",
        code.map_or_else(|| "unavailable".into(), |code| code.to_string()),
    );
    error!(%record, "refusing to start with unsecured service state");
    let record = encode_wide(&record);
    let strings = [record.as_ptr()];
    // SAFETY: source name and insertion strings are NUL-terminated and live
    // until the calls return. Only release a successfully registered handle.
    unsafe {
        let source = RegisterEventSourceW(std::ptr::null(), w!("MioCube").as_ptr());
        if source.is_null() {
            warn!(error = %std::io::Error::last_os_error(), "could not register MioCube Event Log source");
            return;
        }
        const EVENTLOG_ERROR_TYPE: u16 = 1;
        if ReportEventW(
            source,
            EVENTLOG_ERROR_TYPE,
            0,
            1,
            std::ptr::null_mut(),
            1,
            0,
            strings.as_ptr(),
            std::ptr::null(),
        ) == 0
        {
            warn!(error = %std::io::Error::last_os_error(), "could not report machine-state failure to Windows Event Log");
        }
        let _ = DeregisterEventSource(source);
    }
}

pub(super) fn warn_local_api_failure(
    data_dir: &Path,
    operation: &'static str,
    error: &(dyn std::error::Error + 'static),
) {
    // Error text can contain credentials. Persist only the fixed operation
    // label and a numeric OS error code, if present in the error chain.
    let os_error = std::iter::successors(Some(error), |&cause| cause.source())
        .find_map(|cause| cause.downcast_ref::<std::io::Error>()?.raw_os_error());
    let logs_dir = data_dir.join("logs");
    drop(tokio::task::spawn_blocking(move || {
        let message = match os_error {
            Some(code) => format!("local API host operation failed: {operation} (os error {code})"),
            None => format!("local API host operation failed: {operation} (details redacted)"),
        };
        append_durable_service_log(&logs_dir, "WARN", &message);
    }));
}

fn allowed_production_install_roots() -> Vec<(&'static str, PathBuf)> {
    const VARS: [&str; 2] = ["ProgramFiles", "ProgramFiles(x86)"];
    VARS.iter()
        .filter_map(|&var| {
            std::env::var_os(var)
                .filter(|v| !v.is_empty())
                .map(|v| (var, PathBuf::from(v)))
        })
        .collect()
}

fn create_kill_on_close_job() -> Result<HandleGuard, String> {
    // SAFETY: Creates an unnamed Win32 Job Object owned by the returned HandleGuard.
    let job = unsafe { CreateJobObjectW(None, PCWSTR::null()) }
        .map(HandleGuard)
        .map_err(|err| format!("CreateJobObjectW failed: {err}"))?;

    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

    // SAFETY: `info` is a properly initialized `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`
    // struct with matching byte length.
    unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast::<c_void>(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    }
    .map_err(|err| format!("SetInformationJobObject(KILL_ON_JOB_CLOSE) failed: {err}"))?;

    Ok(job)
}

/// Compatibility entry point for callers that only consume success/failure.
pub fn install_service(exe_path: &Path, config: &ServiceConfig) -> Result<(), String> {
    run_machine_plan(InstallOperation::Install, Some(exe_path), config).into_result()
}

pub fn uninstall_service(config: &ServiceConfig) -> Result<(), String> {
    run_machine_plan(InstallOperation::Uninstall, None, config).into_result()
}

/// The CLI resolves the executable only for installation and repair. An
/// uninstall must work even when the original executable or data is gone.
pub fn run_installation(
    operation: InstallOperation,
    scope: InstallScope,
    config: &ServiceConfig,
) -> InstallOutcome {
    match scope {
        InstallScope::Machine => run_machine_plan(operation, None, config),
        InstallScope::User => {
            run_user_plan(operation, config).unwrap_or_else(InstallOutcome::inventory_error)
        }
    }
}

fn run_machine_plan(
    operation: InstallOperation,
    exe_path: Option<&Path>,
    config: &ServiceConfig,
) -> InstallOutcome {
    let intent = if operation == InstallOperation::Uninstall {
        MachineIntent::Uninstall
    } else {
        MachineIntent::Configure(exe_path)
    };
    let inventory = MachineInstaller::inspect(intent, config);
    match inventory {
        Ok((mut installer, desired, actual)) => operation
            .plan(&desired, &InstallInventory::Machine(actual))
            .execute(&mut installer),
        Err(error) => InstallOutcome::inventory_error(error),
    }
}

/// Restore a stopped managed service's registration without running its
/// executable or changing shared policy. The transaction owns the directory
/// and restores the original startup setting only after its own readback.
pub fn restore_service_registration(exe_path: &Path, config: &ServiceConfig) -> Result<(), String> {
    let (mut installer, desired, actual) =
        MachineInstaller::inspect(MachineIntent::RestoreRegistration(exe_path), config)?;
    plan_restore_registration(&desired, &actual)
        .execute(&mut installer)
        .into_result()
}

#[derive(Clone, Copy)]
enum MachineIntent<'a> {
    Configure(Option<&'a Path>),
    Uninstall,
    RestoreRegistration(&'a Path),
}

fn installation_executable(path: Option<&Path>) -> Result<PathBuf, String> {
    let path = match path {
        Some(path) => path.to_owned(),
        None => std::env::current_exe().map_err(|err| format!("current_exe: {err}"))?,
    };
    let canonical = fs::canonicalize(&path)
        .map_err(|err| format!("cannot resolve executable '{}': {err}", path.display()))?;
    Ok(strip_verbatim_prefix(&canonical))
}

struct MachineInstaller {
    scm: ScHandleGuard,
    service: Option<ScHandleGuard>,
    _secured_state: Option<MachineDataGuard>,
    stop_deadline: Option<Instant>,
    restore_registration: bool,
}

impl MachineInstaller {
    fn inspect(
        intent: MachineIntent<'_>,
        config: &ServiceConfig,
    ) -> Result<(Self, InstallationSpec, MachineInventory), String> {
        validate_service_name(&config.service_name)?;
        check_install_scope(InstallScope::Machine)?;
        let uninstall = matches!(intent, MachineIntent::Uninstall);
        let restore_registration = matches!(intent, MachineIntent::RestoreRegistration(_));
        let mut actual = MachineInventory::default();
        let executable = match intent {
            MachineIntent::Uninstall => PathBuf::new(),
            MachineIntent::Configure(path) => installation_executable(path)?,
            MachineIntent::RestoreRegistration(path) => {
                let parent = path
                    .parent()
                    .filter(|_| path.file_name().is_some_and(|name| name == HOST))
                    .ok_or("expected the managed service host path")?;
                let parent = fs::canonicalize(parent).map_err(|err| {
                    format!(
                        "cannot resolve install directory '{}': {err}",
                        parent.display()
                    )
                })?;
                strip_verbatim_prefix(&parent).join(HOST)
            }
        };
        if !uninstall && !config.is_custom_service_name() {
            validate_production_install_path(&executable, &allowed_production_install_roots())?;
        }
        let desired = InstallationSpec::new(config.clone(), executable);
        let (manager_access, access) = if uninstall {
            (
                SC_MANAGER_CONNECT,
                SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE_RIGHT,
            )
        } else {
            (SC_MANAGER_ALL_ACCESS, SERVICE_ALL_ACCESS)
        };
        // SAFETY: Null machine/database selects the local active SCM database.
        let scm = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), manager_access) }
            .map(ScHandleGuard)
            .map_err(|err| format!("OpenSCManagerW failed: {err}"))?;
        let name = encode_wide(&config.service_name);
        // SAFETY: Keep this exact handle through inspection and all mutations.
        let service = match unsafe { OpenServiceW(scm.0, PCWSTR(name.as_ptr()), access) } {
            Ok(service) => Some(ScHandleGuard(service)),
            Err(err) if err.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => None,
            Err(err) => return Err(format!("OpenServiceW failed: {err}")),
        };
        if let Some(service) = &service {
            actual.service = Some(inspect_service(
                service.0,
                uninstall,
                restore_registration.then(|| desired.command()).as_deref(),
            )?);
        }
        if !uninstall && !restore_registration {
            actual.sas_policy = query_software_sas_policy()?;
            actual.data = match fs::symlink_metadata(&config.data_dir) {
                Ok(_) => DataDirectory::Existing,
                Err(err) if err.kind() == io::ErrorKind::NotFound => DataDirectory::Missing,
                Err(err) => return Err(format!("cannot inspect service data directory: {err}")),
            };
        }
        if !restore_registration && !config.is_custom_service_name() {
            actual.tray_command = read_string(HKEY_LOCAL_MACHINE, RUN_KEY, RUN_VALUE_NAME)?;
        }
        let installer = Self {
            scm,
            service,
            _secured_state: None,
            stop_deadline: None,
            restore_registration,
        };
        Ok((installer, desired, actual))
    }

    fn handle(&self) -> Result<SC_HANDLE, String> {
        self.service
            .as_ref()
            .map(|h| h.0)
            .ok_or_else(|| "missing SCM service handle".into())
    }

    fn create(&mut self, desired: &InstallationSpec) -> Result<(), String> {
        let name = encode_wide(&desired.config.service_name);
        let display = encode_wide(&desired.display_name);
        let command = encode_wide(&desired.command());
        // SAFETY: All buffers are NUL-terminated and live through CreateServiceW.
        // On ERROR_SERVICE_EXISTS fail and re-inventory; never adopt that handle.
        let handle = unsafe {
            CreateServiceW(
                self.scm.0,
                PCWSTR(name.as_ptr()),
                PCWSTR(display.as_ptr()),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                if self.restore_registration {
                    SERVICE_DEMAND_START
                } else {
                    SERVICE_AUTO_START
                },
                SERVICE_ERROR_NORMAL,
                PCWSTR(command.as_ptr()),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR::null(),
                PCWSTR::null(),
            )
        }
        .map_err(|err| format!("CreateServiceW failed: {err}"))?;
        self.service = Some(ScHandleGuard(handle));
        Ok(())
    }

    fn update(&self, desired: &InstallationSpec) -> Result<(), String> {
        let display = encode_wide(&desired.display_name);
        let command = encode_wide(&desired.command());
        // SAFETY: All buffers are NUL-terminated and live through ChangeServiceConfigW.
        unsafe {
            ChangeServiceConfigW(
                self.handle()?,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                PCWSTR(command.as_ptr()),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                w!("LocalSystem"),
                PCWSTR::null(),
                PCWSTR(display.as_ptr()),
            )
        }
        .map_err(|err| format!("ChangeServiceConfigW failed: {err}"))
    }

    fn stop(&mut self, name: &str, wait: bool) -> Result<(), String> {
        let service = self.handle()?;
        let deadline = *self
            .stop_deadline
            .get_or_insert_with(|| Instant::now() + UNINSTALL_STOP_TIMEOUT);
        loop {
            let mut status = query_status(service)?;
            if status.dwCurrentState == SERVICE_STOPPED {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "timed out waiting for service '{name}' to stop (last state={})",
                    status.dwCurrentState.0
                ));
            }
            if !wait {
                if status.dwCurrentState == SERVICE_STOP_PENDING {
                    return Ok(());
                }
                if status.dwCurrentState != SERVICE_START_PENDING {
                    // SAFETY: The service handle has SERVICE_STOP; status is writable.
                    match unsafe { ControlService(service, SERVICE_CONTROL_STOP, &mut status) } {
                        Ok(()) => return Ok(()),
                        Err(err) if err.code() == ERROR_SERVICE_NOT_ACTIVE.to_hresult() => {
                            return Ok(());
                        }
                        Err(err) if err.code() == ERROR_SERVICE_CANNOT_ACCEPT_CTRL.to_hresult() => {
                        }
                        Err(err) => return Err(format!("ControlService(STOP) failed: {err}")),
                    }
                }
            }
            std::thread::sleep(UNINSTALL_STOP_POLL);
        }
    }
}

impl InstallExecutor for MachineInstaller {
    fn scope(&self) -> InstallScope {
        InstallScope::Machine
    }

    fn apply(&mut self, step: InstallStep, desired: &InstallationSpec) -> Result<(), String> {
        use InstallStep::*;
        match step {
            PrepareData => {
                self._secured_state = Some(prepare_machine_data(&desired.config)?);
                Ok(())
            }
            CreateService => self.create(desired),
            UpdateService => self.update(desired),
            GrantQueryStatus => ensure_service_query_status_dacl(self.handle()?)
                .map_err(|err| format!("cannot grant SERVICE_QUERY_STATUS: {err}")),
            SetFailureActions => configure_failure_actions(self.handle()?),
            SetFailureFlag => configure_failure_flag(self.handle()?),
            SetSas { from, to } => {
                if query_software_sas_policy()? != from {
                    return Err("SoftwareSASGeneration changed since inventory".into());
                }
                match to {
                    Some(value) => write_registry(
                        HKEY_LOCAL_MACHINE,
                        POLICY_SYSTEM_KEY,
                        SOFTWARE_SAS_VALUE,
                        REG_DWORD,
                        &value.to_le_bytes(),
                    ),
                    None => remove_machine_value(POLICY_SYSTEM_KEY, SOFTWARE_SAS_VALUE),
                }
            }
            RegisterTray => write_string(
                HKEY_LOCAL_MACHINE,
                RUN_KEY,
                RUN_VALUE_NAME,
                &desired.tray_command(),
            ),
            RemoveTray => remove_machine_value(RUN_KEY, RUN_VALUE_NAME),
            StopService | WaitForStop => {
                self.stop(&desired.config.service_name, step == WaitForStop)
            }
            DeleteService => {
                let service = self.handle()?;
                if query_status(service)?.dwCurrentState != SERVICE_STOPPED {
                    return Err("service is not stopped".into());
                }
                // SAFETY: This is the inventoried or newly created service, not a name lookup.
                unsafe { windows::Win32::System::Services::DeleteService(service) }
                    .map_err(|err| format!("DeleteService failed: {err}"))?;
                self.service = None;
                Ok(())
            }
            _ => Err(format!("invalid machine step: {step:?}")),
        }
    }
}

fn query_status(service: SC_HANDLE) -> Result<SERVICE_STATUS, String> {
    let mut status = SERVICE_STATUS::default();
    // SAFETY: The live service handle has SERVICE_QUERY_STATUS.
    unsafe { QueryServiceStatus(service, &mut status) }
        .map_err(|err| format!("QueryServiceStatus failed: {err}"))?;
    Ok(status)
}

const RESET_PERIOD: u32 = 300;
const RESTART_DELAYS: [u32; 3] = [2_000, 5_000, 10_000];

fn inspect_service(
    service: SC_HANDLE,
    uninstall: bool,
    restore_command: Option<&str>,
) -> Result<ServiceInventory, String> {
    let state = match query_status(service)?.dwCurrentState {
        SERVICE_STOPPED => ServiceState::Stopped,
        SERVICE_STOP_PENDING => ServiceState::StopPending,
        _ => ServiceState::Active,
    };
    let mut actual = ServiceInventory {
        state,
        ..Default::default()
    };
    // Do not require READ_CONTROL or SERVICE_QUERY_CONFIG to uninstall.
    if uninstall {
        return Ok(actual);
    }

    // Both SCM config APIs have an 8 KiB maximum. Keep each result and
    // all its inline pointers alive until its last use.
    #[repr(align(8))]
    struct Buffer([u8; 8192]);
    let mut storage = Buffer([0; 8192]);
    let mut needed = 0;
    // SAFETY: The aligned buffer fits each queried structure. Read only
    // after success and copy the returned strings before reusing storage.
    unsafe {
        let config = storage.0.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
        QueryServiceConfigW(service, Some(config), storage.0.len() as u32, &mut needed)
            .map_err(|err| format!("QueryServiceConfigW failed: {err}"))?;
        let config = config.read();
        if config.lpBinaryPathName.is_null() || config.lpDisplayName.is_null() {
            return Err("SCM returned an incomplete service configuration".into());
        }
        actual.command = config
            .lpBinaryPathName
            .to_string()
            .map_err(|err| err.to_string())?;
        actual.display_name = config
            .lpDisplayName
            .to_string()
            .map_err(|err| err.to_string())?;
        let own_process_as_system = config.dwServiceType == SERVICE_WIN32_OWN_PROCESS
            && !config.lpServiceStartName.is_null()
            && config
                .lpServiceStartName
                .to_string()
                .map_err(|err| err.to_string())?
                .eq_ignore_ascii_case("LocalSystem");

        if let Some(command) = restore_command
            && (state != ServiceState::Stopped
                || !own_process_as_system
                || !actual.command.eq_ignore_ascii_case(command))
        {
            return Err("cannot restore over an active or foreign service registration".into());
        }
        actual.auto_start_own_process_as_system = own_process_as_system
            && config.dwStartType == SERVICE_AUTO_START
            && config.dwErrorControl == SERVICE_ERROR_NORMAL;

        QueryServiceConfig2W(
            service,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            Some(&mut storage.0),
            &mut needed,
        )
        .map_err(|err| format!("query FAILURE_ACTIONS failed: {err}"))?;
        let actions = storage.0.as_ptr().cast::<SERVICE_FAILURE_ACTIONSW>().read();
        actual.restart_actions_match = actions.dwResetPeriod == RESET_PERIOD
            && actions.cActions as usize == RESTART_DELAYS.len()
            && !actions.lpsaActions.is_null()
            && std::slice::from_raw_parts(actions.lpsaActions, RESTART_DELAYS.len())
                .iter()
                .zip(RESTART_DELAYS)
                .all(|(action, delay)| action.Type == SC_ACTION_RESTART && action.Delay == delay);

        QueryServiceConfig2W(
            service,
            SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
            Some(&mut storage.0),
            &mut needed,
        )
        .map_err(|err| format!("query FAILURE_ACTIONS_FLAG failed: {err}"))?;
        let flag = storage
            .0
            .as_ptr()
            .cast::<SERVICE_FAILURE_ACTIONS_FLAG>()
            .read();
        actual.recover_non_crash = flag.fFailureActionsOnNonCrashFailures.as_bool();
    }
    actual.query_status_granted = query_status_grant(service)
        .map_err(|err| format!("query service DACL failed: {err}"))?
        .is_none();
    Ok(actual)
}

fn win32_io_error(err: windows::core::Error) -> io::Error {
    io::Error::from_raw_os_error(decode_win32_error_from_hresult(err.code().0))
}

fn ensure_installed_service_query_status_dacl(service_name: &str) -> io::Result<()> {
    let wide_name = encode_wide(service_name);
    // SAFETY: The service name is NUL-terminated; guards close both returned handles.
    unsafe {
        let scm = ScHandleGuard(
            OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
                .map_err(win32_io_error)?,
        );
        let service = ScHandleGuard(
            OpenServiceW(
                scm.0,
                PCWSTR(wide_name.as_ptr()),
                (READ_CONTROL | WRITE_DAC).0,
            )
            .map_err(win32_io_error)?,
        );
        ensure_service_query_status_dacl(service.0)
    }
}

/// Let local CLI clients verify the pipe server's SCM PID even without an
/// interactive logon. Leave the LocalAPI access-tier checks in the pipe server.
fn query_status_grant(service: SC_HANDLE) -> io::Result<Option<LocalFreeGuard>> {
    let mut bytes = 0u32;
    // SAFETY: The first call measures the descriptor. The second writes into
    // aligned storage that stays alive while its DACL is read and merged.
    unsafe {
        match QueryServiceObjectSecurity(service, DACL_SECURITY_INFORMATION.0, None, 0, &mut bytes)
        {
            Err(err) if err.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {}
            Err(err) => return Err(win32_io_error(err)),
            Ok(()) => return Err(io::Error::other("service security descriptor has no data")),
        }
        let mut storage = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        let current = PSECURITY_DESCRIPTOR(storage.as_mut_ptr().cast());
        QueryServiceObjectSecurity(
            service,
            DACL_SECURITY_INFORMATION.0,
            Some(current),
            bytes,
            &mut bytes,
        )
        .map_err(win32_io_error)?;

        let mut present = BOOL::default();
        let mut defaulted = BOOL::default();
        let mut dacl = std::ptr::null_mut();
        GetSecurityDescriptorDacl(current, &mut present, &mut dacl, &mut defaulted)
            .map_err(win32_io_error)?;
        if !present.as_bool() || dacl.is_null() {
            // Replacing an unrestricted DACL would also change unrelated access.
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "service DACL is absent or null",
            ));
        }
        grant_service_query_status(dacl)
    }
}

fn ensure_service_query_status_dacl(service: SC_HANDLE) -> io::Result<()> {
    let Some(merged) = query_status_grant(service)? else {
        return Ok(());
    };
    // SAFETY: The merged ACL remains live while SCM copies the descriptor.
    unsafe {
        let mut absolute = SECURITY_DESCRIPTOR::default();
        let descriptor = PSECURITY_DESCRIPTOR((&raw mut absolute).cast());
        InitializeSecurityDescriptor(descriptor, SECURITY_DESCRIPTOR_REVISION)
            .map_err(win32_io_error)?;
        SetSecurityDescriptorDacl(descriptor, true, Some(merged.0.0.cast()), false)
            .map_err(win32_io_error)?;
        SetServiceObjectSecurity(service, DACL_SECURITY_INFORMATION, descriptor)
            .map_err(win32_io_error)
    }
}

/// Returns no new ACL when an existing allow ACE already grants query status on this service.
///
/// # Safety
/// `dacl` must point to a valid Win32 ACL for the duration of the call.
unsafe fn grant_service_query_status(dacl: *const ACL) -> io::Result<Option<LocalFreeGuard>> {
    // SAFETY: GetAce returns entries inside the caller's live ACL, and the ACE
    // type check establishes the layout before we read the mask and inline SID.
    unsafe {
        for index in 0..u32::from((*dacl).AceCount) {
            let mut ace = std::ptr::null_mut();
            GetAce(dacl, index, &mut ace).map_err(win32_io_error)?;
            let header = *ace.cast::<ACE_HEADER>();
            if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE
                || u32::from(header.AceFlags) & INHERIT_ONLY_ACE.0 != 0
            {
                continue;
            }
            let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
            let sid = PSID((&raw mut (*ace).SidStart).cast());
            if (*ace).Mask & SERVICE_QUERY_STATUS != 0
                && IsWellKnownSid(sid, WinAuthenticatedUserSid).as_bool()
            {
                return Ok(None);
            }
        }

        let mut sid_storage = [0u32; SECURITY_MAX_SID_SIZE as usize / size_of::<u32>()];
        let mut sid_bytes = SECURITY_MAX_SID_SIZE;
        let sid = PSID(sid_storage.as_mut_ptr().cast());
        CreateWellKnownSid(WinAuthenticatedUserSid, None, Some(sid), &mut sid_bytes)
            .map_err(win32_io_error)?;
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: SERVICE_QUERY_STATUS,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: TRUSTEE_W {
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_WELL_KNOWN_GROUP,
                ptstrName: PWSTR(sid.0.cast()),
                ..Default::default()
            },
        };
        let mut merged = std::ptr::null_mut();
        let status = SetEntriesInAclW(Some(&[entry]), Some(dacl), &mut merged);
        let merged = LocalFreeGuard(HLOCAL(merged.cast()));
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status.0 as i32));
        }
        Ok(Some(merged))
    }
}

fn configure_failure_actions(service: SC_HANDLE) -> Result<(), String> {
    let mut actions = RESTART_DELAYS.map(|delay| SC_ACTION {
        Type: SC_ACTION_RESTART,
        Delay: delay,
    });
    let failure_actions = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: RESET_PERIOD,
        lpRebootMsg: PWSTR::null(),
        lpCommand: PWSTR::null(),
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
    };
    // SAFETY: `failure_actions` and its `actions` slice remain valid throughout the call.
    unsafe {
        ChangeServiceConfig2W(
            service,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            Some((&failure_actions as *const SERVICE_FAILURE_ACTIONSW).cast::<c_void>()),
        )
    }
    .map_err(|err| format!("ChangeServiceConfig2W(FAILURE_ACTIONS) failed: {err}"))
}

fn configure_failure_flag(service: SC_HANDLE) -> Result<(), String> {
    let flag = SERVICE_FAILURE_ACTIONS_FLAG {
        fFailureActionsOnNonCrashFailures: BOOL(1),
    };
    // SAFETY: `flag` is a valid SERVICE_FAILURE_ACTIONS_FLAG pointer for this call.
    unsafe {
        ChangeServiceConfig2W(
            service,
            SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
            Some((&flag as *const SERVICE_FAILURE_ACTIONS_FLAG).cast::<c_void>()),
        )
    }
    .map_err(|err| format!("ChangeServiceConfig2W(FAILURE_ACTIONS_FLAG) failed: {err}"))?;

    Ok(())
}

fn query_software_sas_policy() -> Result<Option<u32>, String> {
    let Some(key) = open_query_key(HKEY_LOCAL_MACHINE, POLICY_SYSTEM_KEY)? else {
        return Ok(None);
    };
    let value_name = encode_wide(SOFTWARE_SAS_VALUE);
    let mut reg_type = REG_VALUE_TYPE::default();
    let mut buf = [0u8; 4];
    let mut buf_len = buf.len() as u32;
    // SAFETY: `buf` is a 4-byte writable buffer with `buf_len` matching its size.
    let query_err = unsafe {
        RegQueryValueExW(
            key.0,
            PCWSTR(value_name.as_ptr()),
            None,
            Some(&mut reg_type),
            Some(buf.as_mut_ptr()),
            Some(&mut buf_len),
        )
    };
    if query_err == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if query_err != NO_ERROR {
        return Err(format!(
            "RegQueryValueExW({SOFTWARE_SAS_VALUE}) failed: error {}",
            query_err.0
        ));
    }
    if reg_type == REG_DWORD && buf_len == 4 {
        Ok(Some(u32::from_le_bytes(buf)))
    } else {
        Err(format!(
            "HKLM\\{POLICY_SYSTEM_KEY}\\{SOFTWARE_SAS_VALUE} has unexpected registry type {} (len={buf_len})",
            reg_type.0
        ))
    }
}

fn open_query_key(root: HKEY, path: &str) -> Result<Option<RegKeyGuard>, String> {
    let subkey = encode_wide(path);
    let mut key = HKEY::default();
    // SAFETY: The UTF-16 subkey is terminated and the output is writable.
    let result = unsafe {
        RegOpenKeyExW(
            root,
            PCWSTR(subkey.as_ptr()),
            None,
            KEY_QUERY_VALUE,
            &mut key,
        )
    };
    match result {
        ERROR_FILE_NOT_FOUND => Ok(None),
        NO_ERROR => Ok(Some(RegKeyGuard(key))),
        err => Err(format!("RegOpenKeyExW({path}): error {}", err.0)),
    }
}

fn read_string(root: HKEY, path: &str, name: &str) -> Result<Option<String>, String> {
    let Some(key) = open_query_key(root, path)? else {
        return Ok(None);
    };
    let value = encode_wide(name);
    let mut kind = REG_VALUE_TYPE::default();
    let mut len = 0;
    let query = |data: Option<*mut u8>, kind: &mut REG_VALUE_TYPE, len: &mut u32| {
        // SAFETY: First measure, then supply the measured byte capacity.
        unsafe {
            RegQueryValueExW(
                key.0,
                PCWSTR(value.as_ptr()),
                None,
                Some(kind),
                data,
                Some(len),
            )
        }
    };
    let result = query(None, &mut kind, &mut len);
    if result == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if result != NO_ERROR || kind != REG_SZ || len > 131_072 {
        return Err(format!(
            "invalid registry string {path}\\{name}: error {}",
            result.0
        ));
    }
    let mut data = vec![0u16; (len as usize).div_ceil(2)];
    let result = query(Some(data.as_mut_ptr().cast()), &mut kind, &mut len);
    if result != NO_ERROR || kind != REG_SZ || len % 2 != 0 {
        return Err(format!("cannot read {path}\\{name}: error {}", result.0));
    }
    data.truncate(len as usize / 2);
    if data.last() == Some(&0) {
        data.pop();
    }
    String::from_utf16(&data)
        .map(Some)
        .map_err(|err| err.to_string())
}

fn write_string(root: HKEY, path: &str, name: &str, value: &str) -> Result<(), String> {
    let bytes: Vec<u8> = encode_wide(value)
        .into_iter()
        .flat_map(u16::to_le_bytes)
        .collect();
    write_registry(root, path, name, REG_SZ, &bytes)
}

fn write_registry(
    root: HKEY,
    path: &str,
    name: &str,
    kind: REG_VALUE_TYPE,
    bytes: &[u8],
) -> Result<(), String> {
    let subkey = encode_wide(path);
    let value = encode_wide(name);
    let mut key = HKEY::default();
    // SAFETY: The subkey and value name are terminated; bytes live through the write.
    unsafe {
        let result = RegCreateKeyExW(
            root,
            PCWSTR(subkey.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut key,
            None,
        );
        if result != NO_ERROR {
            return Err(format!("RegCreateKeyExW({path}): error {}", result.0));
        }
        let key = RegKeyGuard(key);
        let result = RegSetValueExW(key.0, PCWSTR(value.as_ptr()), None, kind, Some(bytes));
        if result != NO_ERROR {
            return Err(format!(
                "RegSetValueExW({path}\\{name}): error {}",
                result.0
            ));
        }
    }
    Ok(())
}

fn remove_machine_value(path: &str, name: &str) -> Result<(), String> {
    let subkey = encode_wide(path);
    let value = encode_wide(name);
    // SAFETY: Both strings are terminated and live through the call.
    let result = unsafe {
        RegDeleteKeyValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value.as_ptr()),
        )
    };
    if result != NO_ERROR && result != ERROR_FILE_NOT_FOUND {
        return Err(format!(
            "RegDeleteKeyValueW({path}\\{name}): error {}",
            result.0
        ));
    }
    Ok(())
}

// Classic Explorer integration uses the same in-process command as the
// packaged verb. Package identity remains the signed distributor's job.
const SHELL_CLASS: &str = r"Software\Classes\CLSID\{D2C58F67-6B8F-4A36-B346-8D05B9152D70}";
const SHELL_SERVER: &str =
    r"Software\Classes\CLSID\{D2C58F67-6B8F-4A36-B346-8D05B9152D70}\InprocServer32";
const SHELL_VERB: &str = r"Software\Classes\AllFilesystemObjects\shell\MioCube.SendFiles";

fn shell_location(field: ShellField) -> (&'static str, &'static str) {
    match field {
        ShellField::Server => (SHELL_SERVER, ""),
        ShellField::ThreadingModel => (SHELL_SERVER, "ThreadingModel"),
        ShellField::Title => (SHELL_VERB, "MUIVerb"),
        ShellField::MultiSelect => (SHELL_VERB, "MultiSelectModel"),
        ShellField::Handler => (SHELL_VERB, "ExplorerCommandHandler"),
    }
}

fn check_install_scope(scope: InstallScope) -> Result<(), String> {
    let mut token = HANDLE::default();
    let mut elevation = TOKEN_ELEVATION::default();
    let mut bytes = 0;
    let mut session = 0;
    // SAFETY: Query only this process's token and session. The token guard
    // outlives the fixed-size TokenElevation output.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
            .map_err(|err| format!("OpenProcessToken: {err}"))?;
        let token = HandleGuard(token);
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut bytes,
        )
        .map_err(|err| format!("TokenElevation: {err}"))?;
        if scope == InstallScope::User {
            ProcessIdToSessionId(std::process::id(), &mut session)
                .map_err(|err| format!("ProcessIdToSessionId: {err}"))?;
        }
    }
    match scope {
        InstallScope::Machine if elevation.TokenIsElevated == 0 => {
            Err("run service setup as administrator".into())
        }
        InstallScope::User
            if elevation.TokenIsElevated != 0 || session == 0 || !has_interactive_desktop() =>
        {
            Err("run Explorer setup as the non-elevated interactive user".into())
        }
        _ => Ok(()),
    }
}

fn run_user_plan(
    operation: InstallOperation,
    config: &ServiceConfig,
) -> Result<InstallOutcome, String> {
    check_install_scope(InstallScope::User)?;
    if config.is_custom_service_name() {
        return Err("Explorer integration requires the default service name".into());
    }
    let executable = installation_executable(None)?;
    if operation != InstallOperation::Uninstall {
        let dll = executable.with_file_name("miocube_share_shell.dll");
        let host = executable.file_name().unwrap_or_default().to_string_lossy();
        if !dll.is_file() || !host.eq_ignore_ascii_case("MioCube-Onboarding.exe") {
            return Err(
                "Explorer requires MioCube-Onboarding.exe and miocube_share_shell.dll in the same folder".into(),
            );
        }
    }
    let desired = InstallationSpec::new(config.clone(), executable);
    let mut user = UserInventory {
        verb: open_query_key(HKEY_CURRENT_USER, SHELL_VERB)?.is_some(),
        server: open_query_key(HKEY_CURRENT_USER, SHELL_SERVER)?.is_some(),
        class: open_query_key(HKEY_CURRENT_USER, SHELL_CLASS)?.is_some(),
        ..Default::default()
    };
    if operation != InstallOperation::Uninstall {
        for field in ShellField::ORDER {
            let (path, name) = shell_location(field);
            if let Some(value) = read_string(HKEY_CURRENT_USER, path, name)? {
                user.fields.insert(field, value);
            }
        }
    }
    let plan = operation.plan(&desired, &InstallInventory::User(user));
    let outcome = plan.execute(&mut UserInstaller);
    if !plan.steps().is_empty() {
        // SAFETY: Association changes have no item payload.
        unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    }
    Ok(outcome)
}

struct UserInstaller;

impl InstallExecutor for UserInstaller {
    fn scope(&self) -> InstallScope {
        InstallScope::User
    }

    fn apply(&mut self, step: InstallStep, desired: &InstallationSpec) -> Result<(), String> {
        let path = match step {
            InstallStep::RegisterShell(field) => {
                let (path, name) = shell_location(field);
                return write_string(HKEY_CURRENT_USER, path, name, &field.value(desired));
            }
            InstallStep::RemoveVerb => SHELL_VERB,
            InstallStep::RemoveServer => SHELL_SERVER,
            InstallStep::RemoveClass => SHELL_CLASS,
            _ => return Err(format!("invalid user step: {step:?}")),
        };
        let subkey = encode_wide(path);
        // SAFETY: Non-recursive removal of a product-specific HKCU key.
        let result = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR(subkey.as_ptr())) };
        if result != NO_ERROR && result != ERROR_FILE_NOT_FOUND {
            return Err(format!("RegDeleteKeyW({path}): error {}", result.0));
        }
        Ok(())
    }
}

/// Connects this process to the Windows Service Control Manager and runs
/// `runtime_fn` inside the SCM `ServiceMain` lifecycle.
pub fn run_service_dispatcher<F>(config: ServiceConfig, runtime_fn: F) -> Result<(), String>
where
    F: FnOnce(
            ServiceConfig,
            mpsc::UnboundedReceiver<SupervisorEvent>,
            ServiceStatusReporter,
        ) -> Result<(), String>
        + Send
        + 'static,
{
    let mut wide_name = encode_wide(&config.service_name);
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    {
        let mut slot = SERVICE_BOOTSTRAP.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some(ServiceBootstrap {
            config,
            runtime_fn: Box::new(runtime_fn),
            result_tx,
        });
    }

    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(wide_name.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR::null(),
            lpServiceProc: None,
        },
    ];

    // SAFETY: `table` is properly NULL-terminated and `wide_name` stays alive until
    // `StartServiceCtrlDispatcherW` returns after the service stops.
    let dispatch_result = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
    if let Err(err) = dispatch_result {
        let mut slot = SERVICE_BOOTSTRAP.lock().unwrap_or_else(|e| e.into_inner());
        let _ = slot.take();
        return Err(format!("StartServiceCtrlDispatcherW failed: {err}"));
    }

    result_rx
        .recv()
        .unwrap_or_else(|_| Err("service runtime exited without reporting status".to_owned()))
}

fn report_service_status(
    handle: SERVICE_STATUS_HANDLE,
    state: SERVICE_STATUS_CURRENT_STATE,
    controls_accepted: u32,
    win32_exit_code: u32,
    service_specific_exit_code: u32,
    checkpoint: u32,
    wait_hint_ms: u32,
) {
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: controls_accepted,
        dwWin32ExitCode: win32_exit_code,
        dwServiceSpecificExitCode: service_specific_exit_code,
        dwCheckPoint: checkpoint,
        dwWaitHint: wait_hint_ms,
    };
    // SAFETY: `handle` is the active handle returned by RegisterServiceCtrlHandlerExW.
    unsafe {
        let _ = SetServiceStatus(handle, &status);
    }
}

fn panic_payload_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_owned()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    // Never allow a Rust panic to unwind across the Windows SCM `extern "system"` FFI boundary.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        service_main_inner();
    }));
}

fn service_main_inner() {
    let bootstrap = {
        let mut slot = SERVICE_BOOTSTRAP.lock().unwrap_or_else(|e| e.into_inner());
        slot.take()
    };
    let Some(bootstrap) = bootstrap else {
        return;
    };

    let wide_name = encode_wide(&bootstrap.config.service_name);
    let (event_tx, event_rx) = mpsc::unbounded_channel();

    // SAFETY: Registers `service_ctrl_handler_ex` with SCM for this service name.
    let status_handle = match unsafe {
        RegisterServiceCtrlHandlerExW(
            PCWSTR(wide_name.as_ptr()),
            Some(service_ctrl_handler_ex),
            None,
        )
    } {
        Ok(handle) => handle,
        Err(err) => {
            let _ = bootstrap
                .result_tx
                .send(Err(format!("RegisterServiceCtrlHandlerExW failed: {err}")));
            return;
        }
    };

    let reporter = ServiceStatusReporter::new(status_handle);
    {
        let mut active = ACTIVE_HANDLER.lock().unwrap_or_else(|e| e.into_inner());
        *active = Some(Arc::new(HandlerState {
            reporter: reporter.clone(),
            event_tx,
        }));
    }

    // Remain in SERVICE_START_PENDING until the runtime finishes binding its pipes.
    reporter.report_start_pending(10_000);
    crate::desktop_stream::disable_windows_timer_resolution_throttling();

    let logs_dir = bootstrap.config.logs_dir();
    let secured_state = prepare_machine_data(&bootstrap.config);
    let runtime_result = if let Err(err) = &secured_state {
        report_machine_state_failure(&bootstrap.config.data_dir, err);
        Err(err.clone())
    } else {
        let _ = prune_logs_dir(&logs_dir, &[], DEFAULT_LOG_RETENTION);
        if let Err(err) = ensure_installed_service_query_status_dacl(&bootstrap.config.service_name)
        {
            append_durable_service_log(
                &logs_dir,
                "WARN",
                &format!("could not grant Authenticated Users SERVICE_QUERY_STATUS: {err}"),
            );
        }

        append_durable_service_log(
            &logs_dir,
            "INFO",
            &format!(
                "service_main starting service='{}' data_dir='{}'",
                bootstrap.config.service_name,
                bootstrap.config.data_dir.display()
            ),
        );

        let runtime_fn = bootstrap.runtime_fn;
        let config = bootstrap.config;
        let runtime_reporter = reporter.clone();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            LocalApiServer::prepare_machine_file_staging(&config.data_dir)
                .map_err(|error| format!("cannot prepare CLI file staging: {error}"))?;
            (runtime_fn)(config, event_rx, runtime_reporter)
        })) {
            Ok(res) => res,
            Err(payload) => Err(format!(
                "service runtime panicked: {}",
                panic_payload_message(payload)
            )),
        }
    };

    reporter.report_stop_pending(5_000);

    {
        let mut active = ACTIVE_HANDLER.lock().unwrap_or_else(|e| e.into_inner());
        *active = None;
    }

    // Persist any fatal runtime reason BEFORE reporting SERVICE_STOPPED because SCM
    // may terminate the service process immediately after SERVICE_STOPPED.
    if secured_state.is_ok() {
        if let Err(err) = &runtime_result {
            append_durable_service_log(&logs_dir, "ERROR", &format!("service fatal error: {err}"));
        } else {
            append_durable_service_log(&logs_dir, "INFO", "service stopped cleanly");
        }
    }

    reporter.report_stopped(runtime_result.is_ok());
    let _ = bootstrap.result_tx.send(runtime_result);
}

unsafe extern "system" fn service_ctrl_handler_ex(
    control: u32,
    event_type: u32,
    event_data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: `event_data` is null- and `cbSize`-checked inside `service_ctrl_handler_ex_inner`.
        unsafe { service_ctrl_handler_ex_inner(control, event_type, event_data) }
    }))
    .unwrap_or(NO_ERROR.0)
}

unsafe fn service_ctrl_handler_ex_inner(
    control: u32,
    event_type: u32,
    event_data: *mut c_void,
) -> u32 {
    let state = ACTIVE_HANDLER.lock().ok().and_then(|guard| guard.clone());
    let Some(state) = state else {
        return NO_ERROR.0;
    };

    match control {
        SERVICE_CONTROL_INTERROGATE => NO_ERROR.0,
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            state.reporter.report_stop_pending(10_000);
            let _ = state.event_tx.send(SupervisorEvent::StopRequested);
            NO_ERROR.0
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            let supported = matches!(
                event_type,
                WTS_CONSOLE_CONNECT
                    | WTS_CONSOLE_DISCONNECT
                    | WTS_SESSION_LOGON
                    | WTS_SESSION_LOGOFF
                    | WTS_SESSION_LOCK
                    | WTS_SESSION_UNLOCK
            );
            if supported && !event_data.is_null() {
                // SAFETY: SCM supplies a WTSSESSION_NOTIFICATION buffer for supported
                // SERVICE_CONTROL_SESSIONCHANGE event types; we verify cbSize before reading.
                let notif = unsafe { &*(event_data.cast::<WTSSESSION_NOTIFICATION>()) };
                if notif.cbSize as usize >= size_of::<WTSSESSION_NOTIFICATION>() {
                    let sid = notif.dwSessionId;
                    let mapped = match event_type {
                        WTS_CONSOLE_CONNECT => Some(SupervisorEvent::ConsoleConnect(sid)),
                        WTS_CONSOLE_DISCONNECT => Some(SupervisorEvent::ConsoleDisconnect(sid)),
                        WTS_SESSION_LOGON => Some(SupervisorEvent::SessionLogon(sid)),
                        WTS_SESSION_LOGOFF => Some(SupervisorEvent::SessionLogoff(sid)),
                        WTS_SESSION_LOCK => Some(SupervisorEvent::SessionLock(sid)),
                        WTS_SESSION_UNLOCK => Some(SupervisorEvent::SessionUnlock(sid)),
                        _ => None,
                    };
                    if let Some(event) = mapped {
                        let _ = state.event_tx.send(event);
                    }
                }
            }
            NO_ERROR.0
        }
        SERVICE_CONTROL_POWEREVENT => NO_ERROR.0,
        _ => ERROR_CALL_NOT_IMPLEMENTED.0,
    }
}

/// The supervisor retains the original process handle through startup and
/// retirement. Only the primary thread handle is consumed by resume.
struct AgentProcess {
    pid: u32,
    session_id: u32,
    process_guard: Arc<HandleGuard>,
    thread_guard: Option<HandleGuard>,
}

impl AgentProcess {
    fn terminate_and_wait(&self, exit_code: u32) -> Result<(), String> {
        let pid = self.pid;
        let wait_ms = AGENT_TERMINATE_WAIT_TIMEOUT.as_millis() as u32;
        // SAFETY: this is the original process handle, never a lookup by recycled PID.
        let outcome = unsafe {
            let term_res = TerminateProcess(self.process_guard.0, exit_code);
            let wait = WaitForSingleObject(self.process_guard.0, wait_ms);
            (term_res, wait)
        };

        match outcome {
            (_, wait) if wait == WAIT_OBJECT_0 => {
                info!(pid, "Desktop agent terminated and exited cleanly");
                Ok(())
            }
            (Err(term_err), wait) => Err(format!(
                "TerminateProcess failed for pid={pid} ({term_err}) and WaitForSingleObject returned 0x{:08x}",
                wait.0
            )),
            (Ok(()), wait) if wait == WAIT_TIMEOUT => Err(format!(
                "timed out after {wait_ms}ms waiting for terminated Desktop agent pid={pid} to exit"
            )),
            (Ok(()), other) => Err(format!(
                "unexpected WaitForSingleObject result 0x{:08x} for Desktop agent pid={pid}",
                other.0
            )),
        }
    }

    fn resume(&mut self) -> Result<SpawnedAgentProcess, String> {
        let thread = self.thread_guard.take().expect("resume once");
        // SAFETY: Resumes the newly assigned primary thread; `u32::MAX` signals failure.
        let prev_suspend = unsafe { ResumeThread(thread.0) };
        if prev_suspend == u32::MAX {
            let err = std::io::Error::last_os_error();
            return Err(format!(
                "ResumeThread(session={}, pid={}) failed: {err}",
                self.session_id, self.pid
            ));
        }
        Ok(SpawnedAgentProcess {
            pid: self.pid,
            session_id: self.session_id,
            started_at: Instant::now(),
            handle: Arc::clone(&self.process_guard),
        })
    }
}

/// Spawns the `NT AUTHORITY\SYSTEM` Desktop agent directly into `session_id`
/// using the Win11-verified primary token duplication and `TokenSessionId`
/// reassignment sequence.
pub fn spawn_desktop_agent_in_session(
    exe_path: &Path,
    config: &ServiceConfig,
    session_id: u32,
) -> Result<SpawnedAgentProcess, String> {
    let mut process = spawn_desktop_agent_suspended(exe_path, config, session_id)?;
    process
        .resume()
        .map_err(|err| match process.terminate_and_wait(1) {
            Ok(()) => err,
            Err(cleanup) => format!("{err}; {cleanup}"),
        })
}

fn spawn_desktop_agent_suspended(
    exe_path: &Path,
    config: &ServiceConfig,
    session_id: u32,
) -> Result<AgentProcess, String> {
    let mut raw_token = HANDLE::default();
    // SAFETY: Opens the current LocalSystem service process token with MAXIMUM_ALLOWED.
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ACCESS_MASK(MAXIMUM_ALLOWED),
            &mut raw_token,
        )
    }
    .map_err(|err| format!("OpenProcessToken failed: {err}"))?;
    let token = HandleGuard(raw_token);

    let mut raw_dup = HANDLE::default();
    // SAFETY: Duplicates our SYSTEM token as a primary token suitable for CreateProcessAsUserW.
    unsafe {
        DuplicateTokenEx(
            token.0,
            TOKEN_ACCESS_MASK(MAXIMUM_ALLOWED),
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut raw_dup,
        )
    }
    .map_err(|err| format!("DuplicateTokenEx failed: {err}"))?;
    let dup_token = HandleGuard(raw_dup);

    // SAFETY: `session_id` is a valid u32 buffer whose exact size is passed to SetTokenInformation.
    unsafe {
        SetTokenInformation(
            dup_token.0,
            TokenSessionId,
            (&session_id as *const u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    }
    .map_err(|err| format!("SetTokenInformation(TokenSessionId={session_id}) failed: {err}"))?;

    let mut cmdline = encode_wide(&config.desktop_agent_command_line(exe_path));
    let mut desktop = encode_wide(r"winsta0\default");
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        ..Default::default()
    };
    let mut process_info = PROCESS_INFORMATION::default();
    // Always spawn suspended so Job Object assignment AND pipe identity
    // registration complete strictly before the Desktop agent executes its
    // first instruction and connects to the Agent Named Pipe.
    let creation_flags = CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED;

    // SAFETY: `dup_token` is a primary token reassigned to `session_id`; `cmdline` and `desktop`
    // are mutable NUL-terminated UTF-16 buffers valid for the duration of `CreateProcessAsUserW`.
    unsafe {
        CreateProcessAsUserW(
            Some(dup_token.0),
            PCWSTR::null(),
            Some(PWSTR(cmdline.as_mut_ptr())),
            None,
            None,
            false,
            creation_flags,
            None,
            PCWSTR::null(),
            &startup,
            &mut process_info,
        )
    }
    .map_err(|err| format!("CreateProcessAsUserW(session={session_id}) failed: {err}"))?;

    Ok(AgentProcess {
        pid: process_info.dwProcessId,
        session_id,
        process_guard: Arc::new(HandleGuard(process_info.hProcess)),
        thread_guard: Some(HandleGuard(process_info.hThread)),
    })
}

/// Triggers the Windows Secure Attention Sequence (`Ctrl+Alt+Del`) from the
/// Session 0 `LocalSystem` Host service via `System32\sas.dll!SendSAS(FALSE)`.
///
/// Note: Win32 `SendSAS` returns `void`; returning `Ok(())` confirms that the
/// policy check passed and the SAS request was issued to Windows, not that a
/// secure desktop transition has completed.
pub fn send_sas_as_service() -> Result<(), String> {
    dispatch_sas()
        .map(|SasDispatched| ())
        .map_err(|error| match error {
            SasDispatchError::PolicyBlocked(message) | SasDispatchError::Unavailable(message) => {
                message
            }
        })
}

pub(super) struct SasDispatched;

pub(super) enum SasDispatchError {
    PolicyBlocked(String),
    Unavailable(String),
}

pub(super) fn dispatch_sas() -> Result<SasDispatched, SasDispatchError> {
    use SasDispatchError::{PolicyBlocked, Unavailable};
    match query_software_sas_policy().map_err(Unavailable)? {
        Some(policy) if (policy & 1) != 0 => {}
        Some(policy) => {
            return Err(PolicyBlocked(format!(
                "SendSAS blocked by Windows policy: HKLM\\{POLICY_SYSTEM_KEY}\\{SOFTWARE_SAS_VALUE}={policy} (expected 1 or 3)"
            )));
        }
        None => {
            return Err(PolicyBlocked(format!(
                "SendSAS blocked by Windows policy: HKLM\\{POLICY_SYSTEM_KEY}\\{SOFTWARE_SAS_VALUE} is not configured (expected 1 or 3)"
            )));
        }
    }

    // SAFETY: Loads `sas.dll` strictly from `%SystemRoot%\System32` via
    // `LOAD_LIBRARY_SEARCH_SYSTEM32` to prevent DLL search-order hijacking.
    let module = unsafe { LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
        .map_err(|err| Unavailable(format!("LoadLibraryExW(sas.dll, SYSTEM32) failed: {err}")))?;

    // SAFETY: Resolves the documented `VOID WINAPI SendSAS(BOOL AsUser)` export.
    let proc = unsafe { GetProcAddress(module, s!("SendSAS")) };
    let result = match proc {
        Some(symbol) => {
            // SAFETY: `SendSAS` in `sas.dll` has exact signature `extern "system" fn(BOOL)`.
            let send_sas: unsafe extern "system" fn(BOOL) = unsafe { std::mem::transmute(symbol) };
            // SAFETY: Calling `SendSAS(FALSE)` from a LocalSystem service after verifying policy.
            unsafe {
                send_sas(BOOL(0));
            }
            Ok(SasDispatched)
        }
        None => Err(Unavailable(
            "GetProcAddress(sas.dll, SendSAS) returned null".to_owned(),
        )),
    };

    // SAFETY: Releases the module handle obtained from LoadLibraryExW above.
    unsafe {
        let _ = FreeLibrary(module);
    }
    result
}

/// Runs the Session 0 Windows Host service under Windows SCM.
pub fn run_host_service(config: ServiceConfig) -> Result<(), String> {
    run_service_dispatcher(config, run_host_service_runtime)
}

fn run_host_service_runtime(
    config: ServiceConfig,
    event_rx: mpsc::UnboundedReceiver<SupervisorEvent>,
    status_reporter: ServiceStatusReporter,
) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .map_err(|err| format!("failed to build host service Tokio runtime: {err}"))?;
    runtime.block_on(host_service_async_main(config, event_rx, status_reporter))
}

fn current_active_console_session() -> Option<u32> {
    // SAFETY: `WTSGetActiveConsoleSessionId` takes no pointers and is always safe to call.
    normalize_console_session(unsafe { WTSGetActiveConsoleSessionId() })
}

async fn host_service_async_main(
    config: ServiceConfig,
    mut scm_event_rx: mpsc::UnboundedReceiver<SupervisorEvent>,
    status_reporter: ServiceStatusReporter,
) -> Result<(), String> {
    let logs_dir = config.logs_dir();
    let runtime_log_path = logs_dir.join(format!("service-runtime-{}.log", std::process::id()));
    let _ = prune_logs_dir(
        &logs_dir,
        &[runtime_log_path.as_path()],
        DEFAULT_LOG_RETENTION,
    );
    let (link_log, mut service_link_log, mut active_link_log_path) =
        match open_service_link_log(&logs_dir) {
            Ok((log, path)) => (ServiceLinkLog::Live(log.status()), Some(log), Some(path)),
            Err(err) => (
                ServiceLinkLog::CreationFailed(format!("无法创建服务日志 · {err}")),
                None,
                None,
            ),
        };
    if let Some(link_path) = active_link_log_path.as_deref() {
        let _ = prune_logs_dir(
            &logs_dir,
            &[link_path, runtime_log_path.as_path()],
            DEFAULT_LOG_RETENTION,
        );
    }
    let exe_path = std::env::current_exe()
        .map_err(|err| format!("failed to determine service executable path: {err}"))?;
    let shutdown = CancellationToken::new();
    let user_session_cancel = Arc::new(Mutex::new(CancellationToken::new()));
    let leases = LeaseRegistry::new();
    let agent_hub = AgentBridgeHub::new(Arc::new(ServiceSasDispatcher::system()));
    let user_hub = UserBridgeHub::with_service_node_host(
        config.clone(),
        Arc::clone(&agent_hub),
        leases.clone(),
        link_log,
        shutdown.clone(),
    );
    let (internal_tx, mut internal_rx) = mpsc::unbounded_channel::<AgentEvent>();

    // Bind all hardened Named Pipe listeners before publishing SERVICE_RUNNING.
    let agent_listener = HardenedPipeListener::bind(config.agent_pipe_name(), PipeRole::Agent)
        .map_err(|err| {
            format!(
                "failed to bind agent pipe '{}': {err}",
                config.agent_pipe_name()
            )
        })?;
    let user_listener =
        HardenedPipeListener::bind(config.user_pipe_name(), PipeRole::UserCompanion).map_err(
            |err| {
                format!(
                    "failed to bind user pipe '{}': {err}",
                    config.user_pipe_name()
                )
            },
        )?;
    let cli_listener =
        HardenedPipeListener::bind(config.cli_pipe_name(), PipeRole::Cli).map_err(|err| {
            format!(
                "failed to bind CLI pipe '{}': {err}",
                config.cli_pipe_name()
            )
        })?;
    let node_host = user_hub
        .service_node_host()
        .expect("production node host")
        .clone();
    node_host.set_unattended_open_pending(true);

    let accept_cancel = CancellationToken::new();
    let mut supervisor = SessionSupervisor::new(ScmAgentPlatform {
        exe_path: &exe_path,
        config: &config,
        logs_dir: &logs_dir,
        agent_hub: &agent_hub,
        user_session_cancel: &user_session_cancel,
        events: internal_tx,
    });
    let mut agent_task = tokio::spawn(run_agent_pipe_accept_loop(
        agent_listener,
        config.service_name.clone(),
        Arc::clone(&agent_hub),
        supervisor.admission(),
        accept_cancel.clone(),
        shutdown.clone(),
    ));
    let mut user_task = tokio::spawn(run_user_pipe_accept_loop(
        user_listener,
        Arc::clone(&user_hub),
        accept_cancel.clone(),
        shutdown.clone(),
        Arc::clone(&user_session_cancel),
    ));
    let mut cli_task = tokio::spawn(run_cli_pipe_accept_loop(
        cli_listener,
        node_host.clone(),
        config.clone(),
        leases.clone(),
        shutdown.clone(),
    ));

    // All three local IPC listeners are bound and accepting.
    status_reporter.report_running();
    append_durable_service_log(
        &logs_dir,
        "INFO",
        &format!(
            "SERVICE_RUNNING pipes bound agent='{}' user='{}' cli='{}'",
            config.agent_pipe_name(),
            config.user_pipe_name(),
            config.cli_pipe_name(),
        ),
    );

    // Start Session 0 unattended NativeClient hosting in the background so
    // SERVICE_RUNNING stays immediate while DesktopStream + DesktopInput host
    // bindings come online without waiting for any interactive user login.
    // Recoverable open failures (`HostLease` contention or transient open error)
    // retain error state and retry with bounded backoff until opened or stopped.
    agent_hub.load_host_mute_pref_from_data_dir(&config.data_dir);
    let companion_pid_task = tokio::spawn(run_companion_pid_sync(
        leases.clone(),
        agent_hub.clone(),
        shutdown.child_token(),
    ));
    let open_cancel = shutdown.clone();
    let open_logs_dir = logs_dir.clone();
    let open_host = node_host.clone();
    let open_task = tokio::spawn(async move {
        let mut attempt: usize = 0;
        loop {
            match open_host.try_open_unattended().await {
                Ok(opened) => {
                    open_host.set_startup_error(None);
                    open_host.set_unattended_open_pending(false);
                    if opened {
                        append_durable_service_log(
                            &open_logs_dir,
                            "INFO",
                            "Session 0 unattended NativeClient opened and published",
                        );
                    }
                    break;
                }
                Err(err) if open_cancel.is_cancelled() => {
                    debug!(%err, "Session 0 unattended open cancelled");
                    break;
                }
                Err(err) => {
                    let err_text = err.to_string();
                    open_host.set_startup_error(Some(err_text.clone()));
                    let delay = unattended_open_retry_delay(attempt);
                    attempt = attempt.saturating_add(1);
                    warn!(
                        attempt,
                        retry_in_secs = delay.as_secs(),
                        error = %err_text,
                        "Session 0 unattended open failed; retaining error and retrying"
                    );
                    if attempt == 1 || attempt % 5 == 0 {
                        append_durable_service_log(
                            &open_logs_dir,
                            "WARN",
                            &format!(
                                "Session 0 open attempt {attempt} failed (retrying in {}s): {err_text}",
                                delay.as_secs()
                            ),
                        );
                    }
                    tokio::select! {
                        biased;
                        _ = open_cancel.cancelled() => break,
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
            }
        }
    });

    supervisor.handle_event(SupervisorEvent::Started {
        active_console_session: current_active_console_session(),
    });

    let mut log_maintenance = tokio::time::interval_at(
        tokio::time::Instant::now() + LOG_MAINTENANCE_INTERVAL,
        LOG_MAINTENANCE_INTERVAL,
    );
    log_maintenance.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut log_maintenance_ticks: u64 = 0;

    loop {
        tokio::select! {
            biased;
            event = scm_event_rx.recv() => {
                let Some(event) = event else { break };
                if matches!(event, SupervisorEvent::StopRequested) {
                    break;
                }
                let disconnect = matches!(event, SupervisorEvent::ConsoleDisconnect(_));
                supervisor.handle_event(event);
                // Fast user switching may already have attached a new console.
                if disconnect
                    && let Some(sid) = current_active_console_session()
                    && supervisor.active_console_session() != Some(sid)
                {
                    supervisor.handle_event(SupervisorEvent::ConsoleConnect(sid));
                }
            }
            Some(event) = internal_rx.recv() => supervisor.handle_agent_event(event),
            event = supervisor.next_timeout() => supervisor.handle_agent_event(event),
            _ = log_maintenance.tick() => {
                log_maintenance_ticks = log_maintenance_ticks.wrapping_add(1);
                let link_needs_rotate = active_link_log_path
                    .as_deref()
                    .is_some_and(|path| log_file_exceeds(path, DEFAULT_LOG_RETENTION.max_file_bytes));
                if link_needs_rotate
                    && let (Some(old_log), Some(active_path)) =
                        (service_link_log.take(), active_link_log_path.clone())
                {
                    let logs_dir_bg = logs_dir.clone();
                    let runtime_path_bg = runtime_log_path.clone();
                    if let Ok((new_log, new_path)) = tokio::task::spawn_blocking(move || {
                        rotate_active_link_log(
                            old_log,
                            &logs_dir_bg,
                            &active_path,
                            &runtime_path_bg,
                            DEFAULT_LOG_RETENTION,
                        )
                    })
                    .await
                    {
                        service_link_log = new_log;
                        active_link_log_path = Some(new_path);
                    }
                } else if log_file_exceeds(&runtime_log_path, DEFAULT_LOG_RETENTION.max_file_bytes)
                    || log_maintenance_ticks.is_multiple_of(LOG_PRUNE_EVERY_N_TICKS)
                {
                    let logs_dir_bg = logs_dir.clone();
                    let runtime_path_bg = runtime_log_path.clone();
                    let link_path_bg = active_link_log_path.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let _guard = RUNTIME_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                        let _ = rotate_runtime_log_if_needed(
                            &logs_dir_bg,
                            &runtime_path_bg,
                            DEFAULT_LOG_RETENTION,
                        );
                        let mut active: Vec<&Path> = vec![runtime_path_bg.as_path()];
                        if let Some(link) = link_path_bg.as_deref() {
                            active.push(link);
                        }
                        let _ = prune_logs_dir(&logs_dir_bg, &active, DEFAULT_LOG_RETENTION);
                    })
                    .await;
                }
            }
        }
    }

    // Stop admission but retain active IPC for graceful display/audio/input restoration.
    accept_cancel.cancel();
    status_reporter.report_stop_pending(10_000);
    supervisor.handle_event(SupervisorEvent::StopRequested);
    status_reporter.report_stop_pending(5_000);
    let mut cleanup_errors = Vec::new();
    if let Err(err) = supervisor.finish_stop() {
        cleanup_errors.push(err);
    }

    // Now tear down the Service-side IPC links, UserCompanion pipe loop (and all
    // supervised connection tasks), and Session 0 NativeClient coordinator cleanly
    // before reporting SERVICE_STOPPED.
    shutdown.cancel();
    status_reporter.report_stop_pending(12_000);
    for (task, timeout) in [
        (&mut cli_task, Duration::from_secs(1)),
        (&mut agent_task, Duration::from_secs(2)),
        (&mut user_task, Duration::from_secs(4)),
    ] {
        if tokio::time::timeout(timeout, &mut *task).await.is_err() {
            task.abort();
            let _ = tokio::time::timeout(Duration::from_millis(250), task).await;
        }
    }
    for (name, mut task) in [
        ("unattended node open", open_task),
        ("companion PID sync", companion_pid_task),
    ] {
        match tokio::time::timeout(Duration::from_secs(2), &mut task).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => cleanup_errors.push(format!("{name} task failed during stop: {err}")),
            Err(_) => {
                task.abort();
                let _ = task.await;
                cleanup_errors.push(format!("{name} task did not stop in time"));
            }
        }
    }
    node_host.shutdown().await;
    if let Some(log) = service_link_log.take() {
        let _ = log.finish();
    }
    if !cleanup_errors.is_empty() {
        return Err(format!(
            "Desktop agent teardown did not confirm clean exit: {}",
            cleanup_errors.join("; ")
        ));
    }
    Ok(())
}

fn revoke_user_companions(
    slot: &Arc<Mutex<CancellationToken>>,
    reason: &'static str,
    close_permanently: bool,
) {
    let to_cancel = {
        let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        if close_permanently {
            guard.clone()
        } else {
            std::mem::replace(&mut *guard, CancellationToken::new())
        }
    };
    info!(
        reason,
        close_permanently, "revoking active UserCompanion IPC connections and leases"
    );
    to_cancel.cancel();
}

struct ScmAgentPlatform<'a> {
    exe_path: &'a Path,
    config: &'a ServiceConfig,
    logs_dir: &'a Path,
    agent_hub: &'a AgentBridgeHub,
    user_session_cancel: &'a Arc<Mutex<CancellationToken>>,
    events: mpsc::UnboundedSender<AgentEvent>,
}

impl AgentPlatform for ScmAgentPlatform<'_> {
    type Process = TrackedAgent;
    type WaitHandle = SpawnedAgentProcess;

    fn spawn_suspended(&mut self, session_id: u32) -> Result<(u32, TrackedAgent), String> {
        let job = create_kill_on_close_job()?;
        let process = spawn_desktop_agent_suspended(self.exe_path, self.config, session_id)?;
        Ok((process.pid, TrackedAgent { process, job }))
    }

    fn resume(&mut self, agent: &mut TrackedAgent) -> Result<SpawnedAgentProcess, String> {
        let pid = agent.process.pid;
        // SAFETY: Both handles are owned by this generation. Assignment happens
        // while suspended, so even assignment failure follows confirmed retirement.
        unsafe { AssignProcessToJobObject(agent.job.0, agent.process.process_guard.0) }
            .map_err(|err| format!("AssignProcessToJobObject(pid={pid}) failed: {err}"))?;
        agent.process.resume()
    }

    fn observe_exit(
        &mut self,
        id: AgentIdentity,
        child: SpawnedAgentProcess,
    ) -> Result<(), String> {
        let AgentIdentity {
            generation, pid, ..
        } = id;
        let tx = self.events.clone();
        std::thread::Builder::new()
            .name(format!("miocube-agent-wait-{generation}-{pid}"))
            .spawn(move || {
                let event = match child.wait_for_signal() {
                    Ok(ran_for) => AgentEvent::Exited(id, ran_for),
                    Err(err) => AgentEvent::ObserverFailed(id, err),
                };
                let _ = tx.send(event);
            })
            .map(drop)
            .map_err(|err| format!("could not attach Desktop agent exit waiter pid={pid}: {err}"))
    }

    fn terminate_and_wait(
        &mut self,
        id: AgentIdentity,
        agent: &TrackedAgent,
        reason: &'static str,
    ) -> Result<(), String> {
        // ServiceMain drives Runtime::block_on; the runtime workers remain
        // free to serve IPC. Retirement itself must not require a new thread
        // when waiter thread creation just failed.
        let AgentIdentity {
            generation, pid, ..
        } = id;
        // Attempt graceful P0 Shutdown first so the Desktop Agent can release held
        // inputs, restore display mode, and unmute host audio cleanly before we
        // fall back to TerminateProcess.
        if self.agent_hub.request_graceful_shutdown(generation, reason) {
            let graceful_ms = AGENT_GRACEFUL_SHUTDOWN_TIMEOUT
                .as_millis()
                .min(u32::MAX as u128) as u32;
            // SAFETY: the supervisor retains the original handle throughout retirement.
            if unsafe { WaitForSingleObject(agent.process.process_guard.0, graceful_ms) }
                == WAIT_OBJECT_0
            {
                info!(
                    generation,
                    pid, reason, "Desktop agent exited cleanly after graceful Shutdown"
                );
                return Ok(());
            }
            warn!(
                generation,
                pid,
                graceful_ms,
                "Desktop agent did not exit within graceful Shutdown window; falling back to TerminateProcess"
            );
        }

        agent.process.terminate_and_wait(0)
    }

    fn revoke_companions(&mut self, reason: &'static str, permanent: bool) {
        revoke_user_companions(self.user_session_cancel, reason, permanent);
    }

    fn report_started(&mut self, id: AgentIdentity) {
        let AgentIdentity {
            generation,
            session_id,
            pid,
        } = id;
        info!(
            generation,
            session_id, pid, "spawned Session N SYSTEM Desktop agent"
        );
        append_durable_service_log(
            self.logs_dir,
            "INFO",
            &format!(
                "spawned Desktop agent generation={generation} session={session_id} pid={pid}"
            ),
        );
    }

    fn report_failure(&self, message: &str) {
        error!(error = %message, "Desktop agent supervision failed");
        append_durable_service_log(self.logs_dir, "ERROR", message);
    }
}

const AGENT_GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(1_500);

async fn run_agent_pipe_accept_loop(
    mut listener: HardenedPipeListener,
    service_name: String,
    hub: Arc<AgentBridgeHub>,
    admission: AgentAdmission,
    accept_cancel: CancellationToken,
    shutdown: CancellationToken,
) {
    loop {
        let accepted = tokio::select! {
            _ = accept_cancel.cancelled() => break,
            _ = shutdown.cancelled() => break,
            res = listener.accept_validated(current_active_console_session) => res,
        };
        match accepted {
            Ok((mut pipe, Ok(client))) => {
                // Verify that the connecting SYSTEM client matches the exact
                // `(generation, pid, session_id)` currently owned by the
                // SessionSupervisor — reject stale or unauthorized callers.
                let Some(generation) = admission.generation_for(client.pid, client.session_id)
                else {
                    warn!(
                        pid = client.pid,
                        session_id = client.session_id,
                        "rejecting Agent pipe connection not matching active SessionSupervisor process"
                    );
                    continue;
                };
                let svc = service_name.clone();
                let hub_ref = Arc::clone(&hub);
                let admission = admission.clone();
                let cancel = shutdown.child_token();
                tokio::spawn(async move {
                    let mut reader = FrameReader::new();
                    match complete_agent_server_handshake(
                        &mut pipe,
                        &mut reader,
                        client,
                        &svc,
                        &cancel,
                        HANDSHAKE_TIMEOUT,
                        WRITE_TIMEOUT,
                        current_active_console_session,
                    )
                    .await
                    {
                        Ok(true) => {
                            // Retirement or PID reuse can race the asynchronous handshake.
                            if admission.generation_for(client.pid, client.session_id)
                                != Some(generation)
                            {
                                return;
                            }
                            if let Err(err) = hub_ref
                                .serve_agent_transport_with_reader(
                                    pipe,
                                    reader,
                                    generation,
                                    client.session_id,
                                    cancel,
                                )
                                .await
                            {
                                warn!(
                                    generation,
                                    pid = client.pid,
                                    session_id = client.session_id,
                                    %err,
                                    "Desktop Agent bridge connection closed with error"
                                );
                            }
                        }
                        Ok(false) => {}
                        Err(err) => {
                            warn!(
                                generation,
                                pid = client.pid,
                                session_id = client.session_id,
                                %err,
                                "Desktop Agent handshake rejected"
                            );
                        }
                    }
                });
            }
            Ok((_pipe, Err(err))) => {
                warn!(%err, "rejected unauthorized Desktop Agent pipe client");
            }
            Err(err) => {
                warn!(%err, "Desktop Agent pipe accept failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

fn open_service_link_log(logs_dir: &Path) -> std::io::Result<(LinkLog, PathBuf)> {
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(std::io::Error::other)?;
    let base_path = logs_dir.join(format!(
        "link-{}-{}.log",
        started.as_millis(),
        std::process::id()
    ));
    match LinkLog::start(&base_path) {
        Ok(log) => Ok((log, base_path)),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let seq = LOG_ROTATION_SEQ.fetch_add(1, Ordering::Relaxed);
            let unique_path = logs_dir.join(format!(
                "link-{}-{}-{seq}.log",
                started.as_millis(),
                std::process::id()
            ));
            let log = LinkLog::start(&unique_path)?;
            Ok((log, unique_path))
        }
        Err(err) => Err(err),
    }
}

fn rotate_active_link_log(
    old_log: LinkLog,
    logs_dir: &Path,
    active_path: &Path,
    runtime_path: &Path,
    policy: LogRetentionPolicy,
) -> (Option<LinkLog>, PathBuf) {
    // Finish closes the background writer handle cleanly so Windows rename
    // does not hit ERROR_SHARING_VIOLATION on our own handle.
    if let Err(err) = old_log.finish() {
        warn!(path = %active_path.display(), %err, "link log writer stopped with error before rotation");
    }

    let renamed = rotated_archive_path(logs_dir, active_path)
        .is_some_and(|archive| fs::rename(active_path, &archive).is_ok());
    let (new_log, new_path) = if renamed {
        match LinkLog::start(active_path) {
            Ok(log) => (Some(log), active_path.to_path_buf()),
            Err(err) => {
                warn!(path = %active_path.display(), %err, "could not reopen link log in place; opening fresh file");
                match open_service_link_log(logs_dir) {
                    Ok((log, path)) => (Some(log), path),
                    Err(open_err) => {
                        warn!(%open_err, "could not open replacement service link log");
                        (None, active_path.to_path_buf())
                    }
                }
            }
        }
    } else {
        match open_service_link_log(logs_dir) {
            Ok((log, path)) => (Some(log), path),
            Err(err) => {
                warn!(path = %active_path.display(), %err, "could not rotate active service link log");
                (None, active_path.to_path_buf())
            }
        }
    };

    let _ = prune_logs_dir(logs_dir, &[new_path.as_path(), runtime_path], policy);
    (new_log, new_path)
}

/// High-level Windows SCM status of the MioCube Host Service, queryable from
/// a Medium-IL User Companion process without admin privileges.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServiceStatusKind {
    NotInstalled,
    Stopped,
    Starting,
    Running,
    Stopping,
    Unknown,
}

impl ServiceStatusKind {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Starting | Self::Running)
    }
}

/// Detailed SCM service process state including the OS-authoritative
/// `SERVICE_STATUS_PROCESS.dwProcessId` used to authenticate the User Pipe server.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServiceProcessStatus {
    NotInstalled,
    Stopped,
    Starting { pid: Option<u32> },
    Running { pid: u32 },
    Stopping { pid: Option<u32> },
    Indeterminate,
}

impl ServiceProcessStatus {
    pub fn kind(self) -> ServiceStatusKind {
        match self {
            Self::NotInstalled => ServiceStatusKind::NotInstalled,
            Self::Stopped => ServiceStatusKind::Stopped,
            Self::Starting { .. } => ServiceStatusKind::Starting,
            Self::Running { .. } => ServiceStatusKind::Running,
            Self::Stopping { .. } => ServiceStatusKind::Stopping,
            Self::Indeterminate => ServiceStatusKind::Unknown,
        }
    }

    pub fn service_pid(self) -> Option<u32> {
        match self {
            // Microsoft only guarantees dwProcessId in SERVICE_STATUS_PROCESS
            // while the service is in SERVICE_RUNNING.
            Self::Running { pid } => (pid != 0).then_some(pid),
            Self::NotInstalled
            | Self::Stopped
            | Self::Starting { .. }
            | Self::Stopping { .. }
            | Self::Indeterminate => None,
        }
    }
}

/// Queries the Windows Service Control Manager for the current process state and
/// authoritative PID of `service_name` using read-only
/// `SC_MANAGER_CONNECT | SERVICE_QUERY_STATUS` access (works from unelevated
/// Medium-IL user sessions), propagating real SCM/permission/query failures
/// rather than silently folding them into `NotInstalled` or `Indeterminate`.
pub fn try_query_service_process_status(
    service_name: &str,
) -> Result<ServiceProcessStatus, String> {
    let wide_name = encode_wide(service_name);
    // SAFETY: Read-only SCM query; returned handles are closed by ScHandleGuard.
    let scm = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
        .map(ScHandleGuard)
        .map_err(|err| format!("OpenSCManagerW failed for '{service_name}': {err}"))?;
    let service =
        match unsafe { OpenServiceW(scm.0, PCWSTR(wide_name.as_ptr()), SERVICE_QUERY_STATUS) } {
            Ok(h) => ScHandleGuard(h),
            Err(err) if err.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => {
                return Ok(ServiceProcessStatus::NotInstalled);
            }
            Err(err) => {
                return Err(format!("OpenServiceW('{service_name}') failed: {err}"));
            }
        };
    let mut ssp = SERVICE_STATUS_PROCESS::default();
    let mut bytes_needed = 0u32;
    let buf = unsafe {
        std::slice::from_raw_parts_mut(
            (&mut ssp as *mut SERVICE_STATUS_PROCESS).cast::<u8>(),
            std::mem::size_of::<SERVICE_STATUS_PROCESS>(),
        )
    };
    if let Err(err) = unsafe {
        QueryServiceStatusEx(
            service.0,
            SC_STATUS_PROCESS_INFO,
            Some(buf),
            &mut bytes_needed,
        )
    } {
        return Err(format!(
            "QueryServiceStatusEx('{service_name}') failed: {err}"
        ));
    }
    let pid = (ssp.dwProcessId != 0).then_some(ssp.dwProcessId);
    match ssp.dwCurrentState {
        SERVICE_RUNNING => match pid {
            Some(pid) => Ok(ServiceProcessStatus::Running { pid }),
            None => Err(format!(
                "service '{service_name}' reported SERVICE_RUNNING with dwProcessId == 0"
            )),
        },
        SERVICE_START_PENDING => Ok(ServiceProcessStatus::Starting { pid }),
        SERVICE_STOP_PENDING => Ok(ServiceProcessStatus::Stopping { pid }),
        SERVICE_STOPPED => Ok(ServiceProcessStatus::Stopped),
        _ => Ok(ServiceProcessStatus::Indeterminate),
    }
}

/// Queries the Windows Service Control Manager for the current process state and
/// authoritative PID of `service_name` using read-only
/// `SC_MANAGER_CONNECT | SERVICE_QUERY_STATUS` access (works from unelevated
/// Medium-IL user sessions).
///
/// Logs any real SCM/permission/query failure before falling back to
/// [`ServiceProcessStatus::Indeterminate`]; callers that need structured error
/// propagation should use [`try_query_service_process_status`].
pub fn query_service_process_status(service_name: &str) -> ServiceProcessStatus {
    match try_query_service_process_status(service_name) {
        Ok(status) => status,
        Err(err) => {
            warn!(service_name, error = %err, "SCM service process status query failed");
            ServiceProcessStatus::Indeterminate
        }
    }
}

/// Queries the Windows Service Control Manager for the current state of
/// `service_name` using read-only `SC_MANAGER_CONNECT | SERVICE_QUERY_STATUS`
/// access (works from unelevated Medium-IL user sessions).
pub fn query_service_status_kind(service_name: &str) -> ServiceStatusKind {
    query_service_process_status(service_name).kind()
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
}

/// Resolves the absolute `%SystemRoot%\System32\sc.exe` path via Win32
/// `GetSystemDirectoryW` so elevated UAC execution never relies on `PATH` or CWD.
fn system32_sc_exe_path() -> Result<PathBuf, String> {
    let mut buf = vec![0u16; 260];
    loop {
        // SAFETY: `buf` is a writable UTF-16 buffer of length `buf.len()`.
        let written = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) };
        if written == 0 {
            return Err(format!(
                "GetSystemDirectoryW failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let written = written as usize;
        if written < buf.len() {
            let dir = OsString::from_wide(&buf[..written]);
            let path = PathBuf::from(dir).join("sc.exe");
            if !path.is_absolute() {
                return Err(format!(
                    "resolved System32 sc.exe path is not absolute: '{}'",
                    path.display()
                ));
            }
            return Ok(path);
        }
        if written > 32_768 {
            return Err("GetSystemDirectoryW returned implausibly large path length".to_owned());
        }
        buf.resize(written, 0);
    }
}

/// Invokes UAC (`ShellExecuteW("runas", "<System32>\\sc.exe", ...)`) to start or
/// stop the Windows Host Service on explicit user action from the User Companion tray.
pub fn trigger_elevated_service_control(service_name: &str, start: bool) -> Result<(), String> {
    validate_service_name(service_name)?;
    let sc_exe = system32_sc_exe_path()?;
    let verb = encode_wide("runas");
    let file = encode_wide(&sc_exe.to_string_lossy());
    let action = if start { "start" } else { "stop" };
    let params = encode_wide(&format!("{action} {service_name}"));
    // SAFETY: All PCWSTR pointers are NUL-terminated UTF-16 buffers valid for the call.
    let res = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR(params.as_ptr()),
            PCWSTR::null(),
            SW_HIDE,
        )
    };
    if (res.0 as usize) <= 32 {
        return Err(format!(
            "ShellExecuteW(runas '{}' {action} {service_name}) failed with code {}",
            sc_exe.display(),
            res.0 as usize
        ));
    }
    Ok(())
}

/// Process-lifetime guard holding a per-session named mutex so duplicate
/// `--tray` launches exit silently without popping the existing tray window.
pub struct CompanionInstanceGuard {
    handle: HANDLE,
}

// SAFETY: Win32 mutex handles can be closed from any thread once owned exclusively.
unsafe impl Send for CompanionInstanceGuard {}

impl Drop for CompanionInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() && !self.handle.0.is_null() {
            // SAFETY: handle was returned by `CreateMutexW`.
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

/// Acquires the per-user-session `Local\MioCube.Companion.<key>` mutex.
/// Returns `Ok(Some(guard))` if this process is the primary companion instance,
/// or `Ok(None)` if another companion instance already holds the mutex.
pub fn try_acquire_user_companion_guard(
    instance_key: &str,
) -> Result<Option<CompanionInstanceGuard>, String> {
    let sanitized: String = instance_key
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let name = encode_wide(&format!("Local\\MioCube.Companion.{sanitized}"));
    // SAFETY: `name` is a valid NUL-terminated UTF-16 string.
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }
        .map_err(|err| format!("CreateMutexW failed: {err}"))?;
    let last_err = unsafe { windows::Win32::Foundation::GetLastError() };
    if last_err == windows::Win32::Foundation::ERROR_ALREADY_EXISTS {
        // SAFETY: close the duplicate handle immediately.
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Ok(None);
    }
    Ok(Some(CompanionInstanceGuard { handle }))
}

const MAX_USER_PIPE_ACCEPT_CONCURRENCY: usize = 16;

async fn run_user_pipe_accept_loop(
    mut listener: HardenedPipeListener,
    user_hub: Arc<UserBridgeHub>,
    accept_cancel: CancellationToken,
    shutdown: CancellationToken,
    user_session_cancel: Arc<Mutex<CancellationToken>>,
) {
    let admission = Arc::new(tokio::sync::Semaphore::new(
        MAX_USER_PIPE_ACCEPT_CONCURRENCY,
    ));
    let mut active_tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();

    loop {
        while active_tasks.try_join_next().is_some() {}
        let accepted = tokio::select! {
            _ = accept_cancel.cancelled() => break,
            _ = shutdown.cancelled() => break,
            res = listener.accept_validated(current_active_console_session) => res,
        };
        match accepted {
            Ok((pipe, Ok(client))) => {
                let Ok(permit) = Arc::clone(&admission).try_acquire_owned() else {
                    warn!(
                        pid = client.pid,
                        session_id = client.session_id,
                        "rejecting User Companion pipe connection: admission limit reached"
                    );
                    drop(pipe);
                    continue;
                };
                let hub = Arc::clone(&user_hub);
                let cancel = shutdown.clone();
                let session_cancel = user_session_cancel
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                active_tasks.spawn(async move {
                    if let Err(err) = hub
                        .serve_authenticated_connection(
                            pipe,
                            client,
                            cancel,
                            session_cancel,
                            current_active_console_session,
                            Some(permit),
                            super::ipc::authenticate_user_pipe_role,
                        )
                        .await
                    {
                        warn!(
                            pid = client.pid,
                            session_id = client.session_id,
                            %err,
                            "User Companion pipe connection closed with error"
                        );
                    }
                });
            }
            Ok((_pipe, Err(err))) => {
                warn!(%err, "rejected unauthorized User Companion pipe client");
            }
            Err(err) => {
                warn!(%err, "User Companion pipe accept failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }

    // Drain all supervised connection tasks with a bounded timeout before returning.
    let _ = tokio::time::timeout(Duration::from_secs(3), async {
        while active_tasks.join_next().await.is_some() {}
    })
    .await;
    active_tasks.abort_all();
    let _ = tokio::time::timeout(Duration::from_millis(500), async {
        while active_tasks.join_next().await.is_some() {}
    })
    .await;
}

const MAX_CLI_CONNECTIONS: usize = 32;

async fn run_cli_pipe_accept_loop(
    mut listener: HardenedPipeListener,
    host: Arc<ServiceNodeHost>,
    config: ServiceConfig,
    leases: LeaseRegistry,
    shutdown: CancellationToken,
) {
    let mut connections = tokio::task::JoinSet::new();
    let api = Arc::new(
        LocalApiServer::new_unconfigured(
            config.data_dir.clone(),
            LocalApiHostMode::WindowsService,
            None,
            leases,
        )
        .with_host_hooks(host),
    );
    loop {
        let accepted = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            _ = connections.join_next(), if !connections.is_empty() => continue,
            accepted = listener.accept_cli() => accepted,
        };
        let pipe = match accepted {
            Ok(pipe) => pipe,
            Err(error) => {
                warn!(%error, "CLI pipe accept failed");
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
                continue;
            }
        };
        if connections.len() >= MAX_CLI_CONNECTIONS {
            continue;
        }
        let api = api.clone();
        let cancel = shutdown.child_token();
        connections.spawn(async move {
            // LocalAPI reads policy off-thread and fences this same observation
            // against the live operator epoch after token classification.
            let authenticate = |pipe: &NamedPipeServer, operator: Option<&str>| {
                let tier =
                    validate_cli_pipe_client(pipe, operator).map(LocalApiAccessTier::from)?;
                let mut pid = 0;
                // SAFETY: this is a connected pipe and the PID output is writable.
                unsafe { GetNamedPipeClientProcessId(HANDLE(pipe.as_raw_handle()), &mut pid) }
                    .map_err(std::io::Error::other)?;
                Ok(LocalApiConnectionContext {
                    tier,
                    caller_id: if tier == LocalApiAccessTier::Operator {
                        // The classifier only grants Operator after matching this SID.
                        operator
                            .expect("Operator was matched against this SID")
                            .to_owned()
                    } else {
                        format!("pid:{pid}")
                    },
                    transport_label: "windows-service-pipe".to_owned(),
                })
            };
            if let Err(error) = api
                .serve_authenticated_stream(pipe, authenticate, cancel, None)
                .await
            {
                tracing::debug!(%error, "CLI pipe session closed");
            }
        });
    }

    // Drop in-flight RPCs before ServiceNodeHost releases the NativeClient.
    connections.shutdown().await;
}

fn token_user_sid(token: HANDLE) -> std::io::Result<String> {
    let mut bytes = 0u32;
    // SAFETY: the first call measures the TokenUser buffer and the second
    // writes to aligned storage that is live through SID conversion.
    unsafe {
        match GetTokenInformation(token, TokenUser, None, 0, &mut bytes) {
            Err(error) if error.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {}
            Err(error) => return Err(std::io::Error::other(error)),
            Ok(()) => return Err(std::io::Error::other("TokenUser returned no data")),
        }
        let mut storage = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        GetTokenInformation(
            token,
            TokenUser,
            Some(storage.as_mut_ptr().cast()),
            bytes,
            &mut bytes,
        )
        .map_err(std::io::Error::other)?;
        let user = &*storage.as_ptr().cast::<TOKEN_USER>();
        let mut sid = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut sid).map_err(std::io::Error::other)?;
        let result = sid.to_string().map_err(std::io::Error::other);
        let _ = LocalFree(Some(HLOCAL(sid.0.cast())));
        result
    }
}

/// A per-user standalone LocalAPI listener. Unlike the service listener its
/// DACL never grants access to the Authenticated Users group.
pub struct StandaloneCliPipe {
    name: String,
    owner_sid: String,
    pending: NamedPipeServer,
}

impl StandaloneCliPipe {
    /// Supplies the current account's SID to the kernel DACL, never an input string.
    pub fn bind(profile: Option<&str>) -> std::io::Result<Self> {
        let mut token = HANDLE::default();
        // SAFETY: the process pseudo-handle is valid; OpenProcessToken returns an owned handle.
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
            .map_err(std::io::Error::other)?;
        // SAFETY: token was acquired above and is no longer used after the guard drops.
        let _token = unsafe { OwnedHandle::from_raw_handle(token.0) };
        let owner_sid = token_user_sid(token)?;
        let mut name = format!(r"\\.\pipe\MioCube.Cli.User.{owner_sid}");
        if let Some(profile) = profile {
            name.push('.');
            name.push_str(profile);
        }
        let pending = Self::instance(&name, &owner_sid, true)?;
        Ok(Self {
            name,
            owner_sid,
            pending,
        })
    }

    fn instance(
        name: &str,
        owner_sid: &str,
        first_instance: bool,
    ) -> std::io::Result<NamedPipeServer> {
        let name = encode_wide(name);
        let sddl = encode_wide(&format!("D:P(A;;GA;;;{owner_sid})"));
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: SDDL is NUL-terminated and the allocated descriptor is freed below.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .map_err(std::io::Error::other)?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        let mut access = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first_instance {
            access |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        // SAFETY: Windows copies the live attributes and descriptor during this call.
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                access,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                64 * 1024,
                64 * 1024,
                0,
                Some(&attributes),
            )
        };
        let error = handle.is_invalid().then(std::io::Error::last_os_error);
        // SAFETY: Windows allocated the security descriptor; no handle borrows it.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        }
        if let Some(error) = error {
            return Err(error);
        }
        // SAFETY: transfers ownership of a valid overlapped server handle to Tokio.
        unsafe { NamedPipeServer::from_raw_handle(handle.0) }
    }

    pub async fn accept(&mut self) -> std::io::Result<NamedPipeServer> {
        self.pending.connect().await?;
        let next = Self::instance(&self.name, &self.owner_sid, false)?;
        Ok(std::mem::replace(&mut self.pending, next))
    }

    pub fn owner_sid(&self) -> &str {
        &self.owner_sid
    }

    pub fn authenticate(
        pipe: &NamedPipeServer,
        owner_sid: &str,
    ) -> Result<LocalApiConnectionContext, IpcError> {
        let mut token = HANDLE::default();
        // SAFETY: impersonation lasts only for OpenThreadToken. It never spans
        // an await, and the worker may not continue if reverting fails.
        let token = unsafe {
            ImpersonateNamedPipeClient(HANDLE(pipe.as_raw_handle()))
                .map_err(std::io::Error::other)?;
            let opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token);
            if RevertToSelf().is_err() {
                std::process::abort();
            }
            opened.map_err(std::io::Error::other)?;
            OwnedHandle::from_raw_handle(token.0)
        };
        let sid = token_user_sid(HANDLE(token.as_raw_handle()))?;
        if sid != owner_sid {
            return Err(IpcError::UnauthorizedClient(
                "standalone CLI pipe requires its owner SID".to_owned(),
            ));
        }
        Ok(LocalApiConnectionContext {
            tier: LocalApiAccessTier::Admin,
            caller_id: sid,
            transport_label: "windows-user-pipe".to_owned(),
        })
    }
}

fn has_interactive_desktop() -> bool {
    // SAFETY: Probes whether the current Session N process can open the active input desktop
    // without switching desktops; closes the returned HDESK immediately.
    match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) } {
        Ok(desk) => {
            unsafe {
                let _ = CloseDesktop(desk);
            }
            true
        }
        Err(_) => false,
    }
}

fn run_session_n_startup_recovery(data_dir: &Path, session_id: u32) -> ControlMessage {
    if session_id == 0 || !has_interactive_desktop() {
        warn!(
            session_id,
            "interactive desktop unavailable during agent startup recovery; preserving persisted snapshots"
        );
        return ControlMessage::StartupRecoveryReport {
            interactive_available: false,
            display_modes_restored: 0,
            display_error: Some("interactive desktop unavailable; snapshot preserved".to_owned()),
            audio_mute_restored: false,
            audio_error: None,
        };
    }

    let (display_modes_restored, display_error) =
        match crate::desktop_stream::recover_display_modes(data_dir) {
            Ok(count) => {
                if count > 0 {
                    info!(
                        count,
                        "recovered persisted host display modes in Session N agent"
                    );
                }
                (count, None)
            }
            Err(err) => {
                warn!(%err, "Session N display mode startup recovery failed");
                (0, Some(err.to_string()))
            }
        };

    let (audio_mute_restored, audio_error) =
        match crate::desktop_stream::recover_host_audio_mute(data_dir) {
            Ok(restored) => {
                if restored {
                    info!("recovered persisted host audio mute in Session N agent");
                }
                (restored, None)
            }
            Err(err) => {
                warn!(%err, "Session N host audio mute startup recovery failed");
                (false, Some(err.to_string()))
            }
        };

    ControlMessage::StartupRecoveryReport {
        interactive_available: true,
        display_modes_restored,
        display_error,
        audio_mute_restored,
        audio_error,
    }
}

/// Runs the Session N `SYSTEM` Desktop agent T1 loop: connects to the Host
/// service's `SYSTEM`-only pipe, completes the `Hello`/`Welcome` handshake,
/// executes startup display/audio recovery inside the interactive Session N
/// context (never Session 0), reports recovery status back to the Host service,
/// and maintains a cancel-safe heartbeat until shutdown.
pub fn run_desktop_agent(config: ServiceConfig) -> Result<(), String> {
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };

    // SAFETY: This passes a predefined context before starting the agent's workers.
    // The manifest normally sets it already, in which case Windows rejects this call.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|err| format!("failed to build desktop agent Tokio runtime: {err}"))?;
    runtime.block_on(desktop_agent_async_main(config))
}

async fn desktop_agent_async_main(config: ServiceConfig) -> Result<(), String> {
    let pid = std::process::id();
    let mut session_id = 0u32;
    // SAFETY: Queries the current process's Windows session ID.
    unsafe {
        ProcessIdToSessionId(pid, &mut session_id)
            .map_err(|err| format!("ProcessIdToSessionId failed: {err}"))?;
    }

    if session_id == 0 {
        return Err("desktop recovery requires an interactive session".into());
    }
    // Use the backend's exact store key: its idle watcher and capture worker
    // continue this same controller, even when startup has no input desktop.
    // Execute startup display & audio recovery inside Session N SYSTEM context
    // BEFORE initializing capture/media or reporting readiness to the Service.
    let recovery_dir = config.data_dir.clone();
    let recovery_report = tokio::task::spawn_blocking(move || {
        run_session_n_startup_recovery(&recovery_dir, session_id)
    })
    .await
    .unwrap_or_else(|err| ControlMessage::StartupRecoveryReport {
        interactive_available: false,
        display_modes_restored: 0,
        display_error: Some(format!("startup recovery task panicked: {err}")),
        audio_mute_restored: false,
        audio_error: None,
    });

    let backend = Arc::new(
        WindowsAgentBackend::start(config.data_dir.clone(), session_id)
            .map_err(|err| format!("failed to initialize WindowsAgentBackend: {err}"))?,
    );

    let pipe_name = config.agent_pipe_name();
    let pipe = connect_named_pipe_with_retry(&pipe_name, AGENT_CONNECT_TIMEOUT)
        .await
        .map_err(|err| format!("failed to connect to agent pipe '{pipe_name}': {err}"))?;

    info!(
        agent_pid = pid,
        session_id,
        pipe = %pipe_name,
        "Desktop agent connected to Host service; starting T3 media/input bridge"
    );

    run_agent_bridge_session(
        pipe,
        AgentBridgeConfig { session_id, pid },
        backend,
        Some(recovery_report),
        CancellationToken::new(),
    )
    .await
    .map_err(|err| format!("Desktop agent bridge exited with error: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dacl(sddl: &str) -> (LocalFreeGuard, *const ACL) {
        let sddl = encode_wide(sddl);
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        let mut present = BOOL::default();
        let mut defaulted = BOOL::default();
        let mut dacl = std::ptr::null_mut();
        // SAFETY: The SDDL is NUL-terminated. The guard keeps the resulting
        // descriptor and its inline DACL alive for the test.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
            .unwrap();
            let guard = LocalFreeGuard(HLOCAL(descriptor.0));
            GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted).unwrap();
            assert!(present.as_bool() && !dacl.is_null());
            (guard, dacl)
        }
    }

    // SAFETY: The ACL and its Win32-produced ACEs must remain live throughout.
    unsafe fn ace_bytes(dacl: *const ACL) -> Vec<Vec<u8>> {
        unsafe {
            (0..u32::from((*dacl).AceCount))
                .map(|index| {
                    let mut ace = std::ptr::null_mut();
                    GetAce(dacl, index, &mut ace).unwrap();
                    let len = usize::from((*ace.cast::<ACE_HEADER>()).AceSize);
                    std::slice::from_raw_parts(ace.cast::<u8>(), len).to_vec()
                })
                .collect()
        }
    }

    #[test]
    fn service_query_status_grant_preserves_default_aces_and_is_idempotent() {
        let (_original, original) = test_dacl(concat!(
            "D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)",
            "(A;;CCLCSWLOCRRC;;;IU)(A;;CCLCSWLOCRRC;;;SU)",
        ));
        let (_query_only, query_only) = test_dacl("D:(A;;0x0004;;;AU)");

        // SAFETY: The original, expected, and merged ACLs are guarded above
        // or inside this block; none is attached to a live SCM service.
        unsafe {
            let merged = grant_service_query_status(original).unwrap().unwrap();
            let updated = merged.0.0.cast::<ACL>();
            let mut expected = ace_bytes(query_only);
            expected.extend(ace_bytes(original));
            assert_eq!(ace_bytes(updated), expected);
            assert!(grant_service_query_status(updated).unwrap().is_none());
        }
    }

    #[test]
    fn log_retention_prunes_oldest_per_category_and_caps_total_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path();

        for i in 0..8u32 {
            fs::write(logs.join(format!("link-10000{i}-1.log")), vec![b'L'; 1024]).unwrap();
        }
        for i in 0..7u32 {
            fs::write(
                logs.join(format!("service-runtime-100{i}.log")),
                vec![b'R'; 1024],
            )
            .unwrap();
        }
        for i in 0..6u32 {
            fs::write(
                logs.join(format!("panic-10000{i}-1.log")),
                vec![b'P'; 1024],
            )
            .unwrap();
        }
        let unrelated = logs.join("keep-me.txt");
        fs::write(&unrelated, b"unrelated").unwrap();

        let active_link = logs.join("link-100007-1.log");
        let active_runtime = logs.join("service-runtime-1006.log");
        let policy = LogRetentionPolicy {
            max_file_bytes: 2048,
            max_files_per_category: 5,
            max_total_bytes: 10 * 1024,
        };
        let report = prune_logs_dir(
            logs,
            &[active_link.as_path(), active_runtime.as_path()],
            policy,
        );

        assert!(unrelated.exists());
        assert!(active_link.exists());
        assert!(active_runtime.exists());
        assert!(report.remaining_bytes <= policy.max_total_bytes);
        assert!(report.removed_files >= 11);

        let mut link_count = 0usize;
        let mut runtime_count = 0usize;
        let mut panic_count = 0usize;
        for entry in fs::read_dir(logs).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            match classify_log_file(&name) {
                Some(LogCategory::Link) => link_count += 1,
                Some(LogCategory::ServiceRuntime) => runtime_count += 1,
                Some(LogCategory::Panic) => panic_count += 1,
                None => {}
            }
        }
        assert!(link_count <= 5);
        assert!(runtime_count <= 5);
        assert!(panic_count <= 5);

        // A single oversized historical file from a prior crash must be pruned
        // when it pushes total log directory size above max_total_bytes.
        let giant_old = logs.join("link-000001-9.log");
        fs::write(&giant_old, vec![b'X'; 32 * 1024]).unwrap();
        let after_giant = prune_logs_dir(
            logs,
            &[active_link.as_path(), active_runtime.as_path()],
            policy,
        );
        assert!(!giant_old.exists());
        assert!(after_giant.remaining_bytes <= policy.max_total_bytes);
    }

    #[test]
    fn runtime_and_link_log_rotation_renames_and_reopens_under_cap() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path();
        let policy = LogRetentionPolicy {
            max_file_bytes: 256,
            max_files_per_category: 3,
            max_total_bytes: 4096,
        };

        let runtime_path = logs.join("service-runtime-42.log");
        fs::write(&runtime_path, vec![b'R'; 300]).unwrap();
        assert!(rotate_runtime_log_if_needed(logs, &runtime_path, policy));
        assert!(!runtime_path.exists());
        let rotated_runtime: Vec<_> = fs::read_dir(logs)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("service-runtime-42-rot-") && name.ends_with(".log"))
            .collect();
        assert_eq!(rotated_runtime.len(), 1);

        let (link_log, link_path) = open_service_link_log(logs).unwrap();
        fs::write(&runtime_path, b"fresh runtime line\n").unwrap();
        let (reopened, active_path) =
            rotate_active_link_log(link_log, logs, &link_path, &runtime_path, policy);
        assert_eq!(active_path, link_path);
        assert!(active_path.exists());
        let reopened = reopened.expect("rotated link log must reopen cleanly");
        reopened.finish().unwrap();

        let rotated_links: Vec<_> = fs::read_dir(logs)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("link-") && name.contains("-rot-"))
            .collect();
        assert_eq!(rotated_links.len(), 1);
    }
}

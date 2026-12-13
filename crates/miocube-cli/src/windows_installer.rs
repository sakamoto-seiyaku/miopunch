//! NSIS owns presentation and extraction. Only this process journals machine changes.
use std::{
    io::{Error, Result},
    path::PathBuf,
};
#[cfg(any(windows, test))]
use std::{
    io::{ErrorKind, Read},
    process::{Child, Command, ExitStatus, Output, Stdio},
    sync::mpsc,
    thread::{self, sleep},
    time::{Duration, Instant},
};

use clap::Subcommand;
use miocube_native::windows_service::config::install_plan::release::*;
#[cfg(any(windows, test))]
use miocube_types::{NodeId, host_ipc::LocalApiNodeIdentity};
#[cfg(any(windows, test))]
use serde::{Deserialize, Serialize};
#[cfg(any(windows, test))]
use serde_json::Value;

#[derive(Subcommand)]
pub(crate) enum Action {
    Apply {
        #[arg(long)]
        payload_dir: PathBuf,
        #[arg(long)]
        install_dir: PathBuf,
        #[arg(long, default_value_t = false, action = clap::ArgAction::Set)]
        allow_downgrade: bool,
        #[arg(long)]
        quiet: bool,
    },
    Uninstall {
        #[arg(long)]
        install_dir: PathBuf,
        #[arg(long)]
        purge_identity: bool,
    },
    Recover,
    VerifyManifest {
        #[arg(long)]
        payload_dir: PathBuf,
        #[arg(long)]
        launch_as_user: bool,
    },
}

pub(crate) fn run(action: Action, data: Option<PathBuf>) -> i32 {
    let mut failure = 2;
    match execute(action, data, &mut failure) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("MioCube installer: {error}");
            failure
        }
    }
}

fn execute(action: Action, data: Option<PathBuf>, failure: &mut i32) -> Result<i32> {
    if let Action::VerifyManifest {
        payload_dir,
        launch_as_user,
    } = action
    {
        let manifest = ReleaseManifest::read(&payload_dir)?;
        manifest.verify(&payload_dir, payload_dir.join(UNINSTALL).try_exists()?)?;
        if launch_as_user {
            #[cfg(windows)]
            return machine::launch(&payload_dir);
            #[cfg(not(windows))]
            return Err(Error::other("interactive launch requires Windows"));
        }
        return Ok(0);
    }
    #[cfg(windows)]
    return machine::transaction(action, data, failure);
    #[cfg(not(windows))]
    {
        let _ = (action, data, failure);
        Err(Error::other("machine installation requires x64 Windows"))
    }
}

#[cfg(any(windows, test))]
fn identity_record(name: &str, profile: bool, node: bool) -> bool {
    use miocube_native::{native_network::NodeFileKind, windows_service::config::WINTUN_OWNER};
    (profile
        && matches!(
            name,
            "node.host-lock"
                | "service-config.json"
                | "localapi-operator.json"
                | "desktop-stream-display-restore.json"
                | "audio_mute_restore.json"
                | "receive-dir.json"
                | WINTUN_OWNER
        ))
        || (node
            && (name == "service.paused"
                || NodeFileKind::classify(name).is_some_and(NodeFileKind::purge)))
}

#[cfg(any(windows, test))]
fn machine_path(raw: &str, target: &str, owned: bool, remove: bool) -> (String, bool) {
    let mut parts: Vec<_> = raw.split(';').collect();
    let matches = |s: &&str| {
        s.trim()
            .trim_matches('"')
            .trim_end_matches('\\')
            .eq_ignore_ascii_case(target)
    };
    if remove {
        if owned && let Some(index) = parts.iter().rposition(|part| *part == target) {
            parts.remove(index);
        }
        return (parts.join(";"), false);
    }
    if parts.iter().any(matches) {
        return (raw.into(), owned && parts.contains(&target));
    }
    if raw.is_empty() {
        (target.into(), true)
    } else {
        (format!("{raw};{target}"), true)
    }
}

#[cfg(any(windows, test))]
fn apply_steps(
    phase: &mut Phase,
    mut perform: impl FnMut(Step, Phase) -> Result<()>,
) -> Result<()> {
    use Step::*;
    for step in [Stage, Stop, Switch, Register, Health, Integrate, Commit] {
        let next = phase.next(step)?;
        perform(step, next).map_err(|e| Error::other(format!("{step:?}: {e}")))?;
        *phase = next;
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn wait_for_child(child: &mut Child, name: &str, deadline: Instant) -> Result<ExitStatus> {
    fn poll(child: &mut Child, until: Instant) -> Result<Option<ExitStatus>> {
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(Some(status));
            }
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            sleep(remaining.min(Duration::from_millis(50)));
        }
    }

    let error = match poll(child, deadline) {
        Ok(Some(status)) => return Ok(status),
        Ok(None) => Error::new(ErrorKind::TimedOut, format!("{name} timed out")),
        Err(error) => error,
    };
    // Termination is asynchronous on Windows. Bound the reap too, even if
    // termination fails or the process exits between try_wait and kill.
    let kill = child.kill();
    let outcome = match poll(child, Instant::now() + Duration::from_secs(2)) {
        Ok(Some(_)) => return Err(error),
        Ok(None) => match kill {
            Ok(()) => "child termination not confirmed".to_owned(),
            Err(error) => format!("could not terminate child: {error}"),
        },
        Err(error) => format!("could not confirm child termination: {error}"),
    };
    Err(Error::new(error.kind(), format!("{error}; {outcome}")))
}

#[cfg(any(windows, test))]
fn timed_output(command: &mut Command, name: &str, timeout: Duration) -> Result<Output> {
    // Drain both streams while polling. Never wait indefinitely for EOF:
    // a descendant can inherit the pipe even after the host has exited.
    fn drain(mut pipe: impl Read + Send + 'static) -> Result<mpsc::Receiver<Result<Vec<u8>>>> {
        let (tx, rx) = mpsc::channel();
        thread::Builder::new().spawn(move || {
            let mut bytes = Vec::new();
            let result = pipe.read_to_end(&mut bytes).map(|_| bytes);
            let _ = tx.send(result);
        })?;
        Ok(rx)
    }

    let deadline = Instant::now() + timeout;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = drain(child.stdout.take().unwrap());
    let stderr = drain(child.stderr.take().unwrap());
    let (stdout, stderr) = match (stdout, stderr) {
        (Ok(out), Ok(err)) => (out, err),
        (Err(error), _) | (_, Err(error)) => {
            let _ = wait_for_child(&mut child, name, Instant::now());
            return Err(error);
        }
    };
    let status = wait_for_child(&mut child, name, deadline)?;
    let collect = |rx: mpsc::Receiver<Result<Vec<u8>>>| {
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => Error::new(
                    ErrorKind::TimedOut,
                    format!("{name} timed out reading child output"),
                ),
                mpsc::RecvTimeoutError::Disconnected => Error::other("child output reader failed"),
            })?
    };
    Ok(Output {
        status,
        stdout: collect(stdout)?,
        stderr: collect(stderr)?,
    })
}

#[cfg(any(windows, test))]
#[derive(Debug, PartialEq, Eq)]
enum ServiceRollback<'a> {
    RepairManaged,
    ReuseRegistration { start: &'a str },
    RecreateRegistration,
}

#[cfg(any(windows, test))]
fn service_rollback<'a>(
    previous: Option<&InstalledRelease>,
    current: Option<&'a Service>,
) -> Result<ServiceRollback<'a>> {
    match (previous, current) {
        (Some(InstalledRelease::Managed(_)), _) => Ok(ServiceRollback::RepairManaged),
        (Some(InstalledRelease::PreNsis), Some(service)) => {
            Ok(ServiceRollback::ReuseRegistration {
                start: &service.start,
            })
        }
        (Some(InstalledRelease::PreNsis), None) => Ok(ServiceRollback::RecreateRegistration),
        (None, _) => Err(Error::other(
            "missing original release for service rollback",
        )),
    }
}

/// Down(None) is provisional, never equivalent to Unconfigured. Only a
/// stopped profile can supply the missing ID, before any file switch.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum NodeIntent {
    Unconfigured,
    Active(NodeId),
    Down(Option<NodeId>),
}

#[cfg(any(windows, test))]
impl NodeIntent {
    fn observed(observation: ServiceObservation) -> Self {
        match observation.identity {
            LocalApiNodeIdentity::Unconfigured => Self::Unconfigured,
            LocalApiNodeIdentity::Configured(id) if observation.down => Self::Down(Some(id)),
            LocalApiNodeIdentity::Configured(id) => Self::Active(id),
            LocalApiNodeIdentity::RequiresOfflineRead => Self::Down(None),
        }
    }

    fn bind(self, saved: Option<&str>) -> Result<Self> {
        let identity = match self {
            Self::Unconfigured => LocalApiNodeIdentity::Unconfigured,
            Self::Active(id) | Self::Down(Some(id)) => LocalApiNodeIdentity::Configured(id),
            Self::Down(None) => LocalApiNodeIdentity::RequiresOfflineRead,
        };
        ServiceObservation {
            identity,
            down: matches!(self, Self::Down(_)),
        }
        .verify_offline(saved)?;
        if self == Self::Down(None) {
            let id = saved.ok_or_else(|| Error::other("missing paused identity"))?;
            return Ok(Self::Down(Some(id.parse().map_err(Error::other)?)));
        }
        Ok(self)
    }

    /// The caller already verified the bound identity with SCM stopped.
    /// The running service must independently confirm the expected intent.
    fn verify_host(self, observed: ServiceObservation) -> Result<()> {
        let actual = Self::observed(observed);
        if self != Self::Down(None)
            && (self == actual || matches!((self, actual), (Self::Down(Some(_)), Self::Down(None))))
        {
            Ok(())
        } else {
            Err(Error::other("service identity or pause state changed"))
        }
    }
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Service {
    command: String,
    account: String,
    start: String,
    running: bool,
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct State {
    service: Option<Service>,
    path: String,
    kind: String,
    arp: Value,
    tray: Option<String>,
    sas: Option<u32>,
    shortcut: bool,
    #[serde(default)]
    aumid: Option<String>,
    #[serde(default)]
    activator: Option<String>,
    #[serde(default)]
    toast_server: Option<String>,
}

// Windows PowerShell 5.1 can serialize a function's empty pipeline as {}
// inside a hashtable. Each reader must emit exactly one scalar or explicit $null.
#[cfg(any(windows, test))]
const STATE_READERS: &str = r#"
function Read-ToastServer {
    $key = $lm.OpenSubKey($toastClass)
    if (!$key) { return $null }
    try {
        if ($key.ValueCount -or @($key.GetSubKeyNames() | Where-Object { $_ -ne 'LocalServer32' }).Count) {
            throw 'Foreign Toast class registration'
        }
        $server = $key.OpenSubKey('LocalServer32')
        if (!$server) { return $null }
        try {
            if ($server.SubKeyCount -or @($server.GetValueNames() | Where-Object { $_ -ne '' }).Count) {
                throw 'Foreign Toast server registration'
            }
            if (!$server.ValueCount) { return $null }
            if ($server.GetValueKind('') -ne 'String') { throw 'Foreign Toast server type' }
            $command = $server.GetValue('')
            if ($null -eq $command) { return $null }
            if ($command -isnot [string]) { throw 'Foreign Toast server type' }
            if ($command -eq '') { return $null }
            if ($command -ne ('"' + $exe + '" --tray')) { throw 'Foreign Toast server command' }
            return $command
        } finally { $server.Dispose() }
    } finally { $key.Dispose() }
}
function Read-LinkProperty($id) {
    $text = [LinkProperties]::Read($link, $id)
    if ([string]::IsNullOrEmpty($text)) { return $null }
    return $text
}
function Read-Raw($key, $value, [type]$expected = [string]) {
    $k = $lm.OpenSubKey($key)
    if (!$k) { return $null }
    try {
        $data = $k.GetValue($value, $null, 'DoNotExpandEnvironmentNames')
        if ($null -eq $data) { return $null }
        if ($data -isnot $expected) { throw "Unexpected registry value type: $key\$value" }
        # An empty machine Path and a zero SAS policy are real values.
        if ($key -eq $run -and $data -eq '') { return $null }
        return $data
    } finally { $k.Dispose() }
}
"#;

#[cfg(windows)]
mod machine {
    use super::*;
    use miocube_native::windows_service::{
        DEFAULT_SERVICE_NAME, ServiceConfig,
        config::win32_wide_path,
        scm::{ServiceProcessStatus, try_query_service_process_status},
    };
    use serde_json::json;
    use std::{
        ffi::OsString,
        fs::{self, File},
        io::Write,
        os::windows::{ffi::OsStringExt, io::FromRawHandle, process::CommandExt},
        path::Path,
        ptr::{null, null_mut},
    };
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HWND},
        Security::{
            GetTokenInformation, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_ELEVATION,
            TOKEN_QUERY, TokenElevation,
        },
        Storage::FileSystem::{MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW},
        System::Threading::{
            CREATE_NO_WINDOW, CreateMutexW, CreateProcessWithTokenW, OpenProcess, OpenProcessToken,
            PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
        },
        UI::{
            Shell::{
                CSIDL_COMMON_APPDATA, CSIDL_COMMON_PROGRAMS, CSIDL_PROGRAM_FILES, CSIDL_SYSTEM,
                SHGetFolderPathW,
            },
            WindowsAndMessaging::{
                EnumWindows, GetShellWindow, GetWindowThreadProcessId, HWND_BROADCAST,
                PostThreadMessageW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_QUIT,
                WM_SETTINGCHANGE,
            },
        },
    };

    const RECOVERY: &str = "recover.exe";
    const OLD: &str = "previous";
    const NEW: &str = "staged";
    const TASK: &str = "MioCube Installer Recovery";
    const SERVICE_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

    fn ensure(condition: bool, reason: &str) -> Result<()> {
        if condition {
            Ok(())
        } else {
            Err(Error::other(reason))
        }
    }

    fn folder(id: u32) -> Result<PathBuf> {
        let mut buf = [0u16; 260];
        // SAFETY: SHGetFolderPathW writes at most MAX_PATH units.
        let hr =
            unsafe { SHGetFolderPathW(null_mut(), id as i32, null_mut(), 0, buf.as_mut_ptr()) };
        ensure(hr == 0, "cannot resolve system directory")?;
        let end = buf
            .iter()
            .position(|c| *c == 0)
            .ok_or_else(|| Error::other("invalid system path"))?;
        Ok(OsString::from_wide(&buf[..end]).into())
    }

    fn check_path(path: &Path) -> Result<()> {
        ensure(path.is_absolute(), "absolute path required")?;
        for entry in path.ancestors() {
            match reject_link(entry) {
                Ok(_) => (),
                Err(e) if e.kind() == ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn check_target(target: &Path) -> Result<()> {
        let base = folder(CSIDL_PROGRAM_FILES)?;
        let name = target
            .file_name()
            .and_then(|v| v.to_str())
            .unwrap_or_default();
        ensure(
            safe_component(name)
                && (name == "MioCube" || name.starts_with("MioCube-"))
                && target
                    .as_os_str()
                    .as_encoded_bytes()
                    .eq_ignore_ascii_case(base.join(name).as_os_str().as_encoded_bytes()),
            "expected a MioCube directory directly under 64-bit Program Files",
        )?;
        check_path(target)
    }

    fn lock() -> Result<File> {
        let name: Vec<_> = "Global\\MioCube.Install\0".encode_utf16().collect();
        // SAFETY: name is terminated. No ownership request; existence is the lease.
        unsafe {
            let handle = CreateMutexW(null(), 0, name.as_ptr());
            if handle.is_null() {
                return Err(Error::last_os_error());
            }
            let exists = GetLastError() == ERROR_ALREADY_EXISTS;
            let guard = File::from_raw_handle(handle);
            ensure(!exists, "another installation is active")?;
            Ok(guard)
        }
    }

    fn save(path: &Path, value: &impl Serialize) -> Result<()> {
        let temp = path.with_extension("tmp");
        if temp.try_exists()? {
            drop(read_transaction_file(&temp)?);
            fs::remove_file(&temp)?;
        }
        let mut out = create_transaction_file(&temp)?;
        out.write_all(&serde_json::to_vec(value)?)?;
        out.sync_all()?;
        drop(out);
        publish(&temp, path, true)
    }

    fn copy(from: &Path, to: &Path) -> Result<()> {
        reject_link(from)?;
        // Even a partially copied release must pass ACL verification after
        // a crash, before Set-ProgramAcl grants ordinary users read access.
        let mut missing = Vec::new();
        for dir in to.ancestors().skip(1) {
            if dir.try_exists()? {
                break;
            }
            missing.push(dir);
        }
        for dir in missing.into_iter().rev() {
            create_transaction_directory(dir)?;
        }
        let mut source = File::open(from)?;
        let mut dest = create_transaction_file(to)?;
        std::io::copy(&mut source, &mut dest)?;
        dest.sync_all()
    }

    // PowerShell is only a typed adapter to inbox Windows management APIs.
    // No command string contains paths or data supplied by the caller.
    const PRELUDE: &str = r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$lm = [Microsoft.Win32.RegistryKey]::OpenBaseKey('LocalMachine','Registry64')
$environment = 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment'
$arp = 'SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\MioCube'
$run = 'SOFTWARE\Microsoft\Windows\CurrentVersion\Run'
$policy = 'SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System'
$target = $env:MIO_TARGET
$exe = Join-Path $target 'MioCube-Onboarding.exe'
$link = $env:MIO_LINK
$task = $env:MIO_TASK
$helper = Join-Path $env:MIO_WORK 'recover.exe'
$toastClass = 'SOFTWARE\Classes\CLSID\{742484b1-611b-4db4-b0cf-0ecb8e3fba79}'
$toastServer = "$toastClass\LocalServer32"
function Load-LinkProperties {
    # System.AppUserModel.ID (5), System.AppUserModel.ToastActivatorCLSID (26).
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class LinkProperties {
    [StructLayout(LayoutKind.Sequential, Pack=4)]
    struct Key { public Guid fmt; public uint id; }
    [StructLayout(LayoutKind.Explicit, Size=24)]
    struct Variant {
        [FieldOffset(0)] public ushort type;
        [FieldOffset(8)] public IntPtr data;
    }
    [ComImport, Guid("886d8eeb-8cf2-4446-8d02-cdba1dbdcf99"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface Store {
        void GetCount(out uint count);
        void GetAt(uint index, out Key key);
        void GetValue(ref Key key, out Variant value);
        void SetValue(ref Key key, ref Variant value);
        void Commit();
    }
    [DllImport("shell32.dll", CharSet=CharSet.Unicode, ExactSpelling=true, PreserveSig=false)]
    static extern void SHGetPropertyStoreFromParsingName(string path, IntPtr context,
        uint flags, ref Guid iid, [MarshalAs(UnmanagedType.Interface)] out Store store);
    [DllImport("ole32.dll")] static extern int PropVariantClear(ref Variant value);
    static Key Property(uint id) {
        return new Key { fmt = new Guid("9f4c2855-9f79-4b39-a8d0-e1d42de1d5f3"), id = id };
    }
    static Store Open(string path, uint flags) {
        Guid iid = typeof(Store).GUID;
        Store store;
        SHGetPropertyStoreFromParsingName(path, IntPtr.Zero, flags, ref iid, out store);
        return store;
    }
    public static string Read(string path, uint id) {
        Store store = Open(path, 0);
        Key key = Property(id);
        Variant value = new Variant();
        try {
            store.GetValue(ref key, out value);
            if (value.type == 0) return null;
            if (id == 5 && value.type == 31) return Marshal.PtrToStringUni(value.data);
            if (id == 26 && value.type == 72)
                return ((Guid)Marshal.PtrToStructure(value.data, typeof(Guid))).ToString("B");
            throw new InvalidOperationException("Unexpected shortcut property type");
        } finally { PropVariantClear(ref value); Marshal.ReleaseComObject(store); }
    }
    static void Set(Store store, uint id, string text) {
        Key key = Property(id);
        Variant value = new Variant();
        try {
            if (!String.IsNullOrEmpty(text)) {
                if (id == 5) {
                    value.type = 31;
                    value.data = Marshal.StringToCoTaskMemUni(text);
                } else {
                    Guid clsid = new Guid(text);
                    value.type = 72;
                    value.data = Marshal.AllocCoTaskMem(16);
                    Marshal.StructureToPtr(clsid, value.data, false);
                }
            }
            store.SetValue(ref key, ref value);
        } finally { PropVariantClear(ref value); }
    }
    public static void Write(string path, string app, string clsid) {
        Store store = Open(path, 2);
        try {
            Set(store, 5, app);
            Set(store, 26, clsid);
            store.Commit();
        } finally { Marshal.ReleaseComObject(store); }
    }
}
'@
}
function Get-Companions {
    Get-CimInstance Win32_Process -Filter "Name='MioCube-Onboarding.exe'" | Where-Object {
        $_.ExecutablePath -eq $exe -and $_.SessionId -ne 0 -and
        $_.CommandLine -notmatch '\s--(desktop-agent|service|standalone)(\s|$)'
    }
}
function Put($key, $value, $data, $kind) {
    $k = $lm.CreateSubKey($key)
    try {
        if ($null -eq $data) { $k.DeleteValue($value, $false) }
        else { $k.SetValue($value, $data, $kind) }
        $k.Flush()
    } finally { $k.Dispose() }
}
function Set-ProgramAcl($p) {
    $item = Get-Item -LiteralPath $p -Force
    $acl = $item.GetAccessControl()
    if ($item.PSIsContainer) {
        $acl.SetSecurityDescriptorSddlForm('O:BAD:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;0x1200a9;;;BU)')
    } else {
        $acl.SetSecurityDescriptorSddlForm('O:BAD:P(A;;FA;;;BA)(A;;FA;;;SY)(A;;0x1200a9;;;BU)')
    }
    $item.SetAccessControl($acl)
}
"#;

    struct Paths {
        store: TransactionStore,
        target: PathBuf,
        data: PathBuf,
        work: PathBuf,
        link: PathBuf,
    }

    impl Paths {
        fn new(store: TransactionStore, id: &str, target: PathBuf, data: PathBuf) -> Result<Self> {
            check_target(&target)?;
            ensure(
                data == folder(CSIDL_COMMON_APPDATA)?.join("MioCube"),
                "unexpected identity directory",
            )?;
            let work = store.work(id)?;
            let link = folder(CSIDL_COMMON_PROGRAMS)?.join("MioCube.lnk");
            for path in [&data, &work, &link] {
                check_path(path)?;
            }
            Ok(Self {
                store,
                target,
                data,
                work,
                link,
            })
        }

        fn ps(&self, script: &str) -> Result<String> {
            let system = folder(CSIDL_SYSTEM)?;
            let shell = system.join(r"WindowsPowerShell\v1.0");
            let output = Command::new(shell.join("powershell.exe"))
                .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
                .arg(format!("{PRELUDE}\n{STATE_READERS}\n{script}"))
                .current_dir(&system)
                .env("PSModulePath", shell.join("Modules"))
                .env("MIO_TARGET", &self.target)
                .env("MIO_WORK", &self.work)
                .env("MIO_LINK", &self.link)
                .env("MIO_TASK", TASK)
                .creation_flags(CREATE_NO_WINDOW)
                .output()?;
            if !output.status.success() {
                return Err(Error::other(
                    String::from_utf8_lossy(&output.stderr).into_owned(),
                ));
            }
            String::from_utf8(output.stdout).map_err(Error::other)
        }

        fn validate_acl(&self) -> Result<()> {
            self.ps(r#"
function Assert-Protected($p) {
    $a = Get-Acl -LiteralPath $p
    $trusted = @('S-1-5-18','S-1-5-32-544','S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464')
    $sid = [Security.Principal.SecurityIdentifier]
    if ($a.GetOwner($sid).Value -notin $trusted) { throw "Unexpected owner: $p" }
    $rules = $a.GetAccessRules($true,$true,$sid)
    if (!$rules.Count) { throw "Missing ACL: $p" }
    foreach ($r in $rules) {
        if ($r.AccessControlType -eq 'Allow' -and !($r.PropagationFlags -band 2) -and
            ($r.FileSystemRights.value__ -band 0x500d0156) -and $r.IdentityReference.Value -notin $trusted) {
            throw "Writable program path: $p"
        }
    }
}
foreach ($root in @($target,$env:MIO_WORK,$link)) {
    if (Test-Path -LiteralPath $root) {
        Assert-Protected $root
        if (Test-Path -LiteralPath $root -PathType Container) {
            Get-ChildItem -LiteralPath $root -Force -Recurse | ForEach-Object {
                if ($_.Attributes -band 1024) { throw 'Reparse point' }
                Assert-Protected $_.FullName
            }
        }
    }
}
"#)?;
            Ok(())
        }

        fn arm(&self) -> Result<()> {
            let mut helper = create_transaction_file(&self.work.join(RECOVERY))?;
            std::io::copy(&mut File::open(std::env::current_exe()?)?, &mut helper)?;
            helper.sync_all()?;
            drop(helper);
            self.ps(r#"
$action = New-ScheduledTaskAction -Execute $helper -Argument 'internal-installer recover'
$boot = New-ScheduledTaskTrigger -AtStartup
$settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
Register-ScheduledTask -TaskName $task -Action $action -Trigger $boot -Settings $settings -User SYSTEM -RunLevel Highest | Out-Null
"#)?;
            Ok(())
        }

        fn disarm(&self) -> Result<()> {
            self.ps(r#"
$t = Get-ScheduledTask -TaskPath '\' | Where-Object TaskName -eq $task
if ($t) {
    if ($t.Actions.Execute -ne $helper -or $t.Actions.Arguments -ne 'internal-installer recover') {
        throw 'Recovery task ownership changed'
    }
    Unregister-ScheduledTask -TaskName $task -Confirm:$false
}
"#)?;
            Ok(())
        }

        fn state(&self) -> Result<State> {
            let raw = self.ps(r#"
$services = @(Get-CimInstance Win32_Service -Filter "Name='MioCubeHostService'")
$svc = $null
if ($services.Count -gt 1) { throw 'Ambiguous service registration' }
if ($services.Count -eq 1) {
    $s = $services[0]
    if ($s.ServiceType -ne 'Own Process' -or $s.State -notin @('Running','Stopped')) {
        throw 'Unexpected service type or transitional state'
    }
    $start = switch ($s.StartMode) {
        'Auto' { if ($s.DelayedAutoStart) { 'delayed-auto' } else { 'auto' } }
        'Manual' { 'demand' }
        'Disabled' { 'disabled' }
        default { throw 'Unexpected service start mode' }
    }
    $svc = @{command=$s.PathName; account=$s.StartName; start=$start; running=($s.State -eq 'Running')}
}
$k = $lm.OpenSubKey($environment)
$kind = $k.GetValueKind('Path').ToString()
if ($kind -notin @('String','ExpandString')) { throw 'Unsupported machine Path type' }
$values = $null
$key = $lm.OpenSubKey($arp)
if ($key) {
    $values = @{}
    foreach ($n in $key.GetValueNames()) {
        if ($key.GetValueKind($n) -notin @('String','DWord')) { throw 'Unexpected uninstall value' }
        $values[$n] = $key.GetValue($n)
    }
}
$shortcut = Test-Path -LiteralPath $link
if ($shortcut -and (New-Object -ComObject WScript.Shell).CreateShortcut($link).TargetPath -ne $exe) {
    throw 'Foreign Start menu shortcut'
}
$app = $null
$clsid = $null
if ($shortcut) {
    Load-LinkProperties
    $app = Read-LinkProperty 5
    $clsid = Read-LinkProperty 26
}
@{aumid=$app; activator=$clsid; toast_server=(Read-ToastServer); service=$svc; path=(Read-Raw $environment 'Path'); kind=$kind; arp=$values;
  tray=(Read-Raw $run 'MioCube'); sas=(Read-Raw $policy 'SoftwareSASGeneration' ([int]));
  shortcut=$shortcut} | ConvertTo-Json -Compress -Depth 5
"#)?;
            let state: State = serde_json::from_str(&raw)?;
            let exe = self.target.join(HOST);
            let config = ServiceConfig::new(None, Some(self.data.clone())).map_err(Error::other)?;
            if let Some(service) = &state.service {
                ensure(
                    service
                        .command
                        .eq_ignore_ascii_case(&config.service_command_line(&exe))
                        && service.account.eq_ignore_ascii_case("LocalSystem"),
                    "BlockedUntrustedPath: service command or account",
                )?;
            }
            ensure(
                state.tray.as_ref().is_none_or(|v| {
                    v.eq_ignore_ascii_case(&ServiceConfig::tray_autostart_command_line(&exe))
                }) && (state.arp.is_null()
                    || state.arp["InstallLocation"] == self.target.to_string_lossy().as_ref()),
                "foreign Run or uninstall registration",
            )?;
            Ok(state)
        }

        fn integrate(&self, before: &State, desired: &State) -> Result<()> {
            let request = self.work.join("registration.json");
            save(&request, &json!({"before":before, "desired":desired}))?;
            self.ps(r#"
$j = Get-Content -Raw -Encoding UTF8 -LiteralPath (Join-Path $env:MIO_WORK 'registration.json') | ConvertFrom-Json
$v = $j.desired
$current = Read-Raw $environment 'Path'
if ($current -cne $v.path) {
    if ($current -cne $j.before.path) { throw 'Machine PATH changed concurrently' }
    Put $environment 'Path' $v.path $v.kind
}
if ((Read-Raw $run 'MioCube') -cne $v.tray) { Put $run 'MioCube' $v.tray 'String' }
$sas = Read-Raw $policy 'SoftwareSASGeneration' ([int])
if ($sas -ne $v.sas) {
    if ($sas -ne $j.before.sas) { throw 'SAS policy changed concurrently' }
    Put $policy 'SoftwareSASGeneration' $v.sas 'DWord'
}
$oldServer = Read-ToastServer
if ($oldServer -ne $v.toast_server -and $oldServer -ne $j.before.toast_server) {
    throw 'Toast server changed concurrently'
}
if ($v.toast_server) {
    Put $toastServer '' $v.toast_server 'String'
} else {
    $lm.DeleteSubKey($toastServer, $false)
    $lm.DeleteSubKey($toastClass, $false)
}
if ((Test-Path -LiteralPath $link) -and (New-Object -ComObject WScript.Shell).CreateShortcut($link).TargetPath -ne $exe) {
    throw 'Shortcut ownership changed'
}
if ($v.shortcut) {
    $lnk = (New-Object -ComObject WScript.Shell).CreateShortcut($link)
    $lnk.TargetPath = $exe
    $lnk.WorkingDirectory = $target
    $lnk.Save()
    Load-LinkProperties
    [LinkProperties]::Write($link, $v.aumid, $v.activator)
    Set-ProgramAcl $link
} elseif (Test-Path -LiteralPath $link) {
    [IO.File]::Delete($link)
}
$key = $lm.OpenSubKey($arp)
if ($key) {
    $owner = $key.GetValue('InstallLocation')
    $key.Dispose()
    if ($owner -and $owner -ne $target) { throw 'Uninstall registration changed' }
}
if ($null -eq $v.arp) {
    $lm.DeleteSubKey($arp, $false)
} else {
    Put $arp 'InstallLocation' $target 'String'
    foreach ($item in $v.arp.psobject.Properties) {
        if ($item.Value -is [string]) { Put $arp $item.Name $item.Value 'String' }
        else { Put $arp $item.Name ([int]$item.Value) 'DWord' }
    }
    $key = $lm.OpenSubKey($arp, $true)
    foreach ($n in $key.GetValueNames()) {
        if ($n -notin $v.arp.psobject.Properties.Name) { $key.DeleteValue($n) }
    }
    $key.Flush()
    $key.Dispose()
}
"#)?;
            if before.path != desired.path {
                let name: Vec<_> = "Environment\0".encode_utf16().collect();
                // SAFETY: name is valid throughout the synchronous broadcast.
                unsafe {
                    SendMessageTimeoutW(
                        HWND_BROADCAST,
                        WM_SETTINGCHANGE,
                        0,
                        name.as_ptr() as isize,
                        SMTO_ABORTIFHUNG,
                        2000,
                        null_mut(),
                    );
                }
            }
            Ok(())
        }

        fn desired(&self, old: &State, release: Option<&ReleaseManifest>) -> Result<State> {
            let mut state = old.clone();
            let target = self.target.to_string_lossy();
            let (path, owned) = machine_path(
                &old.path,
                &target,
                old.arp["PathOwned"] == 1,
                release.is_none(),
            );
            state.path = path;
            state.shortcut = release.is_some();
            state.aumid = release.map(|_| "MioCube.Desktop.Companion".into());
            state.activator = release.map(|_| "{742484b1-611b-4db4-b0cf-0ecb8e3fba79}".into());
            state.toast_server =
                release.map(|_| format!(r#""{}" --tray"#, self.target.join(HOST).display()));
            let Some(release) = release else {
                state.service = None;
                state.tray = None;
                state.arp = Value::Null;
                return Ok(state);
            };
            let config = ServiceConfig::new(None, Some(self.data.clone())).map_err(Error::other)?;
            let host = self.target.join(HOST);
            state.tray = Some(ServiceConfig::tray_autostart_command_line(&host));
            state.service.get_or_insert_with(|| Service {
                command: config.service_command_line(&host),
                account: "LocalSystem".into(),
                start: "auto".into(),
                running: true,
            });
            state.sas = Some(if matches!(old.sas, Some(2 | 3)) { 3 } else { 1 });
            let uninstall = format!("\"{}\"", self.target.join(UNINSTALL).display());
            let bytes = release.files.iter().map(|f| f.size).sum::<u64>()
                + self.work.join(NEW).join(UNINSTALL).metadata()?.len()
                + self.work.join(NEW).join(MANIFEST).metadata()?.len();
            state.arp = json!({
                "DisplayName": "MioCube", "Publisher": "MioCube", "DisplayVersion": release.version,
                "InstallLocation": target, "DisplayIcon": host, "PathOwned": i32::from(owned),
                "UninstallString": uninstall, "QuietUninstallString": format!("{uninstall} /S"),
                "EstimatedSize": bytes.div_ceil(1024), "NoModify": 1, "NoRepair": 1,
            });
            Ok(state)
        }

        fn sc(&self, verb: &str, extra: &[&str]) -> Result<()> {
            let system = folder(CSIDL_SYSTEM)?;
            let name = format!("sc {verb}");
            let output = timed_output(
                Command::new(system.join("sc.exe"))
                    .current_dir(system)
                    .args([verb, DEFAULT_SERVICE_NAME])
                    .args(extra)
                    .creation_flags(CREATE_NO_WINDOW),
                &name,
                SERVICE_COMMAND_TIMEOUT,
            )?;
            command_result(&name, output)
        }

        fn stop(&self) -> Result<()> {
            let current = self.state()?;
            let pids = self.ps("Get-Companions | ForEach-Object { $_.ProcessId }")?;
            let pids: Vec<u32> = pids
                .split_whitespace()
                .map(str::parse)
                .collect::<std::result::Result<_, _>>()
                .map_err(Error::other)?;
            if !pids.is_empty() {
                // WM_CLOSE only hides the companion. Ask the UI message loop to exit.
                // SAFETY: enumeration is synchronous and pids outlives the callback.
                unsafe { EnumWindows(Some(quit_ui), (&pids as *const Vec<u32>) as isize) };
                self.ps(r#"
$until = [DateTime]::UtcNow.AddSeconds(15)
while (Get-Companions) {
    if ([DateTime]::UtcNow -gt $until) { throw 'Exit MioCube from the tray in each user session' }
    Start-Sleep -Milliseconds 250
}
"#)?;
            }
            if current.service.is_some_and(|s| s.running) {
                self.sc("stop", &[])?;
            }
            wait_for_service(false)?;
            self.ps(r#"
$until = [DateTime]::UtcNow.AddSeconds(25)
while (Get-CimInstance Win32_Process -Filter "Name='MioCube-Onboarding.exe'" | Where-Object ExecutablePath -eq $exe) {
    if ([DateTime]::UtcNow -gt $until) { throw 'Close all MioCube windows and tray instances before retrying' }
    Start-Sleep -Milliseconds 250
}
"#)?;
            Ok(())
        }

        fn host(&self, flag: &str) -> Result<()> {
            let result = timed_output(
                Command::new(self.target.join(HOST))
                    .current_dir(&self.target)
                    .args([flag, "--data-dir"])
                    .arg(&self.data)
                    .creation_flags(CREATE_NO_WINDOW),
                flag,
                SERVICE_COMMAND_TIMEOUT,
            )?;
            command_result(flag, result)?;
            if flag == "--uninstall-service" {
                wait_for_service(true)?;
            }
            Ok(())
        }

        fn restore_service(
            &self,
            previous: Option<&InstalledRelease>,
            service: &Service,
        ) -> Result<()> {
            // Recheck ownership after the directory switch. state() rejects a
            // foreign command, account or service type before any SCM mutation.
            let current = self.state()?.service;
            let current_start = match service_rollback(previous, current.as_ref())? {
                ServiceRollback::RepairManaged => {
                    self.host("--repair-service")?;
                    "auto"
                }
                ServiceRollback::ReuseRegistration { start } => start,
                ServiceRollback::RecreateRegistration => {
                    // Never execute an arbitrary command from a recovery journal.
                    let config =
                        ServiceConfig::new(None, Some(self.data.clone())).map_err(Error::other)?;
                    let command = config.service_command_line(&self.target.join(HOST));
                    ensure(
                        service.command.eq_ignore_ascii_case(&command)
                            && service.account.eq_ignore_ascii_case("LocalSystem"),
                        "unexpected pre-NSIS service snapshot",
                    )?;
                    self.sc(
                        "create",
                        &["binPath=", &service.command, "start=", "demand"],
                    )?;
                    "demand"
                }
            };
            self.restore_start(service, current_start)
        }

        fn restore_start(&self, service: &Service, current_start: &str) -> Result<()> {
            // A service may have been disabled while it was still running.
            let start = if service.running && service.start == "disabled" {
                "demand"
            } else {
                &service.start
            };
            if start != current_start {
                self.sc("config", &["start=", start])?;
            }
            if service.running {
                let result = self.sc("start", &[]);
                if service.start == "disabled" {
                    self.sc("config", &["start=", "disabled"])?;
                }
                result?;
            }
            Ok(())
        }

        fn verify_node(&self, expected: &State, node: NodeIntent) -> Result<()> {
            if expected.service.as_ref().is_some_and(|s| s.running) {
                node.verify_host(online(&self.target.join(CLI))?)
            } else {
                ensure(
                    offline(&self.data)? == node,
                    "offline identity or pause state changed",
                )
            }
        }

        fn verify(&self, expected: &State, node: NodeIntent) -> Result<()> {
            self.verify_node(expected, node)?;
            ensure(
                self.state()? == *expected,
                "machine state readback mismatch",
            )
        }
    }

    unsafe extern "system" fn quit_ui(window: HWND, context: isize) -> i32 {
        // SAFETY: supplied by stop() for the duration of EnumWindows.
        unsafe {
            let mut pid = 0;
            let thread = GetWindowThreadProcessId(window, &mut pid);
            if (&*(context as *const Vec<u32>)).contains(&pid) {
                PostThreadMessageW(thread, WM_QUIT, 0, 0);
            }
        }
        1
    }

    fn wait_for_service(deleted: bool) -> Result<()> {
        let start = Instant::now();
        loop {
            let status =
                try_query_service_process_status(DEFAULT_SERVICE_NAME).map_err(Error::other)?;
            if status == ServiceProcessStatus::NotInstalled
                || (!deleted && status == ServiceProcessStatus::Stopped)
            {
                return Ok(());
            }
            ensure(
                start.elapsed() < Duration::from_secs(30),
                "SCM stop/delete timeout",
            )?;
            sleep(Duration::from_millis(150));
        }
    }

    fn command_result(command: &str, output: std::process::Output) -> Result<()> {
        if output.status.success() {
            return Ok(());
        }
        Err(Error::other(format!(
            "{command} failed ({}): {} {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim(),
            String::from_utf8_lossy(&output.stdout).trim(),
        )))
    }

    fn node_path(data: &Path) -> Result<PathBuf> {
        match machine_node_root(data)? {
            Some(NodeRoot::Flat) => Ok(data.to_owned()),
            Some(NodeRoot::Nested) => Ok(data.join("node")),
            None => Err(Error::other("missing configured node directory")),
        }
    }

    fn offline(data: &Path) -> Result<NodeIntent> {
        let Some(id) = offline_node_id(data)? else {
            return Ok(NodeIntent::Unconfigured);
        };
        let id = id.parse().map_err(Error::other)?;
        let dir = node_path(data)?;
        let _guard = pin_machine_profile(data)?;
        Ok(if node_paused(&dir)? {
            NodeIntent::Down(Some(id))
        } else {
            NodeIntent::Active(id)
        })
    }

    fn online(cli: &Path) -> Result<ServiceObservation> {
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            ensure(!remaining.is_zero(), "service status timed out")?;
            let result = timed_output(
                Command::new(cli)
                    .args(["status", "--service-name", DEFAULT_SERVICE_NAME, "--json"])
                    .creation_flags(CREATE_NO_WINDOW),
                "service status",
                remaining,
            )?;
            if let Ok(value) = serde_json::from_slice::<Value>(&result.stdout)
                && value["snapshot"]["stage"] != "starting"
            {
                return observe_status(result.status.code().unwrap_or(-1), &value);
            }
            sleep(
                Duration::from_millis(250).min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Journal {
        id: String,
        incoming: Option<ReleaseManifest>,
        node_root: Option<NodeRoot>,
        phase: Phase,
        target: PathBuf,
        data: PathBuf,
        before: State,
        after: Option<State>,
        previous: Option<InstalledRelease>,
        inventory: Vec<ReleaseFile>,
        node: NodeIntent,
        uninstall: bool,
        purge: bool,
        empty_target: bool,
    }

    impl Journal {
        fn validate(&self) -> Result<()> {
            let managed = matches!(self.previous, Some(InstalledRelease::Managed(_)));
            ensure(
                self.uninstall == self.incoming.is_none()
                    && (!self.uninstall || managed)
                    && (!self.purge || self.uninstall)
                    && (self.node_root.is_none() || self.purge)
                    && (!self.empty_target || self.previous.is_none())
                    && (!matches!(self.previous, Some(InstalledRelease::PreNsis))
                        || (self.before.service.is_some() && self.before.arp.is_null())),
                "inconsistent transaction ownership",
            )?;
            if let Some(release) = &self.incoming {
                release.validate()?;
            }
            if let Some(previous) = &self.previous {
                previous.validate_snapshot(&self.inventory)?;
            } else {
                ensure(self.inventory.is_empty(), "unexpected backup inventory")?;
            }
            match &self.after {
                None => ensure(
                    matches!(self.phase, Phase::Staging | Phase::Cleaning),
                    "missing desired machine state",
                ),
                Some(after) => ensure(
                    self.phase != Phase::Staging
                        && self.uninstall == after.service.is_none()
                        && self.uninstall == after.arp.is_null(),
                    "invalid desired machine state",
                ),
            }
        }

        // Check the whole tree before touching any of it. Missing files are
        // normal during staging and cleanup, but unknown entries never are.
        fn check_work(&self, work: &Path) -> Result<()> {
            if !work.try_exists()? {
                return ensure(
                    matches!(self.phase, Phase::Staging | Phase::Cleaning),
                    "missing installer work directory",
                );
            }
            let _pin = pin_transaction_directory(work)?;
            for entry in fs::read_dir(work)? {
                let entry = entry?;
                let path = entry.path();
                let meta = reject_link(&path)?;
                match entry.file_name().to_str() {
                    Some(RECOVERY | "registration.json" | "registration.tmp") if meta.is_file() => {
                        ()
                    }
                    Some(NEW | "discard") if meta.is_dir() => {
                        self.incoming
                            .as_ref()
                            .ok_or_else(|| Error::other("unexpected staged release"))?
                            .check_partial(&path)?;
                    }
                    Some(OLD) if meta.is_dir() && self.phase != Phase::Staging => {
                        if let Some(previous) = &self.previous {
                            previous.check_partial(&path, &self.inventory)?;
                        } else {
                            ensure(
                                self.empty_target && fs::read_dir(&path)?.next().is_none(),
                                "unexpected backup directory",
                            )?;
                        }
                    }
                    _ => {
                        return Err(Error::other(format!(
                            "unknown installer work object: {}",
                            path.display()
                        )));
                    }
                }
            }
            Ok(())
        }

        fn checkpoint(&mut self, paths: &Paths, phase: Phase) -> Result<()> {
            let previous = self.phase;
            self.phase = phase;
            if let Err(error) = paths.store.checkpoint(self) {
                self.phase = previous;
                if previous == Phase::Staging {
                    self.after = None;
                }
                return Err(error);
            }
            Ok(())
        }

        fn bind_stopped(&mut self, paths: &Paths) -> Result<()> {
            self.node = self.node.bind(offline_node_id(&self.data)?.as_deref())?;
            if matches!(self.node, NodeIntent::Down(Some(_))) {
                let dir = node_path(&self.data)?;
                let _guard = pin_machine_profile(&self.data)?;
                set_node_paused(&dir, true)?;
            }
            ensure(
                offline(&self.data)? == self.node,
                "stopped node state changed",
            )?;
            // Stop and Switch share Phase::Applying. Persist the resolved
            // identity even though the phase itself did not advance.
            paths.store.checkpoint(self)
        }

        fn apply(
            &mut self,
            paths: &Paths,
            payload: Option<(&Path, &ReleaseManifest)>,
        ) -> Result<()> {
            let staged = paths.work.join(NEW);
            let backup = paths.work.join(OLD);
            let mut phase = self.phase;
            apply_steps(&mut phase, |step, next| {
                match step {
                    Step::Stage => {
                        create_transaction_directory(&paths.work)?;
                        paths.arm()?;
                        self.node = if self.before.service.as_ref().is_some_and(|s| s.running) {
                            NodeIntent::observed(online(&std::env::current_exe()?)?)
                        } else {
                            offline(&self.data)?
                        };
                        if let Some((source, release)) = payload {
                            create_transaction_directory(&staged)?;
                            for file in &release.files {
                                copy(&source.join(&file.path), &staged.join(&file.path))?;
                            }
                            copy(&source.join(MANIFEST), &staged.join(MANIFEST))?;
                            copy(&source.with_file_name(UNINSTALL), &staged.join(UNINSTALL))?;
                            release.verify(&staged, true)?;
                            paths.ps(r#"
$stage = Join-Path $env:MIO_WORK 'staged'
Set-ProgramAcl $stage
Get-ChildItem -LiteralPath $stage -Force -Recurse | ForEach-Object { Set-ProgramAcl $_.FullName }
"#)?;
                        }
                        paths.validate_acl()?;
                        self.after = Some(paths.desired(&self.before, payload.map(|(_, r)| r))?);
                    }
                    Step::Stop => {
                        paths.stop()?;
                        self.verify_backup(paths)?;
                        self.bind_stopped(paths)?;
                        if self.uninstall && self.purge {
                            self.node_root = machine_node_root(&self.data)?;
                        }
                    }
                    Step::Switch => {
                        if self.uninstall {
                            paths.host("--uninstall-service")?;
                        }
                        if self.previous.is_some() || self.empty_target {
                            publish(&paths.target, &backup, false)?;
                        }
                        if let Some((_, release)) = payload {
                            publish(&staged, &paths.target, false)?;
                            release.verify(&paths.target, true)?;
                        }
                    }
                    Step::Register => {
                        if !self.uninstall {
                            paths.host(if self.before.service.is_some() {
                                "--repair-service"
                            } else {
                                "--install-service"
                            })?;
                            // A Down health reply may omit the ID. Compare the
                            // switched profile while still stopped, before SCM start.
                            ensure(
                                offline(&self.data)? == self.node,
                                "identity changed after switch",
                            )?;
                            paths.restore_start(
                                self.after.as_ref().unwrap().service.as_ref().unwrap(),
                                "auto",
                            )?;
                        }
                    }
                    Step::Health => paths.verify_node(self.after.as_ref().unwrap(), self.node)?,
                    Step::Integrate => {
                        let after = self.after.as_ref().unwrap();
                        paths.integrate(&self.before, after)?;
                        ensure(paths.state()? == *after, "installer readback mismatch")?;
                    }
                    Step::Commit => (),
                    Step::Restore | Step::Cleanup => unreachable!(),
                }
                if next != self.phase {
                    self.checkpoint(paths, next)?;
                }
                Ok(())
            })
        }

        fn rollback(&mut self, paths: &Paths) -> Result<()> {
            self.checkpoint(paths, self.phase.next(Step::Restore)?)?;
            let old = paths.work.join(OLD);
            let files = file_rollback(
                self.previous.is_some() || self.empty_target,
                old.try_exists()?,
                paths.target.try_exists()?,
            )?;
            if matches!(files, FileRollback::RestoreBackup { .. })
                && let Some(previous) = &self.previous
            {
                ensure(
                    previous.inventory(&old)? == self.inventory,
                    "damaged installer backup",
                )?;
            }
            if matches!(
                files,
                FileRollback::RemoveNew | FileRollback::RestoreBackup { discard_new: true }
            ) {
                self.incoming
                    .as_ref()
                    .ok_or_else(|| Error::other("unexpected replacement directory"))?
                    .check_partial(&paths.target)?;
            }
            let current = paths.state()?;
            if files == FileRollback::KeepOriginal
                && current == self.before
                && !matches!(self.node, NodeIntent::Down(_))
            {
                self.verify_backup(paths)?;
                return paths.verify(&self.before, self.node);
            }
            paths.stop()?;
            self.bind_stopped(paths)?;
            if self.before.service.is_none() && current.service.is_some() {
                paths.host("--uninstall-service")?;
            }
            if matches!(
                files,
                FileRollback::RemoveNew | FileRollback::RestoreBackup { discard_new: true }
            ) {
                publish(&paths.target, &paths.work.join("discard"), false)?;
            }
            if matches!(files, FileRollback::RestoreBackup { .. }) {
                publish(&old, &paths.target, false)?;
            }
            self.verify_backup(paths)?;
            if let Some(service) = &self.before.service {
                ensure(
                    offline(&self.data)? == self.node,
                    "rollback identity changed",
                )?;
                paths.restore_service(self.previous.as_ref(), service)?;
            }
            paths.integrate(self.after.as_ref().unwrap(), &self.before)?;
            paths.verify(&self.before, self.node)
        }

        fn verify_backup(&self, paths: &Paths) -> Result<()> {
            if let Some(manifest) = &self.previous {
                ensure(
                    manifest.inventory(&paths.target)? == self.inventory,
                    "incomplete restoration",
                )?;
            } else {
                ensure(
                    paths.target.try_exists()? == self.empty_target
                        && (!self.empty_target || fs::read_dir(&paths.target)?.next().is_none()),
                    "unexpected program directory",
                )?;
            }
            Ok(())
        }

        fn finish(&mut self, paths: &Paths) -> Result<i32> {
            self.validate()?;
            self.check_work(&paths.work)?;
            match self.phase.recovery() {
                Step::Restore => {
                    if let Err(error) = self.rollback(paths) {
                        self.checkpoint(paths, Phase::RecoveryNeeded)?;
                        return Err(error);
                    }
                }
                Step::Commit => self.checkpoint(paths, Phase::Committed)?,
                Step::Cleanup => (),
                _ => unreachable!(),
            }
            if self.phase.may_purge(
                self.uninstall,
                self.purge,
                matches!(self.previous, Some(InstalledRelease::Managed(_))),
            ) && paths.data.try_exists()?
            {
                ensure(
                    paths.state()?.service.is_none(),
                    "service reappeared during purge",
                )?;
                purge_identity(&paths.data, self.node_root)
                    .map_err(|e| Error::other(format!("purge identity: {e}")))?;
            }
            // Never repeat rollback or a completed purge while retiring the
            // helper. This checkpoint also covers a crash after task removal.
            if self.phase != Phase::Cleaning {
                self.checkpoint(paths, self.phase.next(Step::Cleanup)?)?;
            }
            if paths.work.try_exists()? {
                paths
                    .disarm()
                    .map_err(|e| Error::other(format!("remove recovery task: {e}")))?;
            }
            paths.store.retire(self)
        }
    }

    /// The machine mutex spans discovery through retirement. Only the small
    /// journal directory is renamed. The helper (possibly running) and every
    /// reboot deletion stay in a unique, never republished sibling tree.
    struct TransactionStore {
        live: PathBuf,
        bootstrap: PathBuf,
    }

    impl TransactionStore {
        fn new(base: &Path) -> Self {
            Self {
                live: base.join("MioCube.install"),
                bootstrap: base.join("MioCube.install.new"),
            }
        }

        fn work(&self, id: &str) -> Result<PathBuf> {
            ensure(
                id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit()),
                "invalid installer transaction id",
            )?;
            Ok(self.live.with_file_name(format!("MioCube.install-{id}")))
        }

        fn begin(&self, journal: &Journal) -> Result<()> {
            journal.validate()?;
            ensure(
                journal.phase == Phase::Staging && !self.work(&journal.id)?.try_exists()?,
                "invalid new transaction",
            )?;
            create_transaction_directory(&self.bootstrap)?;
            save(&self.bootstrap.join(JOURNAL), journal)?;
            publish(&self.bootstrap, &self.live, false)
        }

        fn checkpoint(&self, journal: &Journal) -> Result<()> {
            save(&self.live.join(JOURNAL), journal)
        }

        fn discover(&self) -> Result<Option<Journal>> {
            check_path(&self.live)?;
            check_path(&self.bootstrap)?;
            let live = journal_layout(&self.live)?;
            let bootstrap = journal_layout(&self.bootstrap)?;
            ensure(
                live == JournalLayout::Absent || bootstrap == JournalLayout::Absent,
                "conflicting installer transactions",
            )?;
            // The live directory is only ever published and retired by
            // rename. A missing live journal is damage, not a bootstrap.
            ensure(
                matches!(live, JournalLayout::Absent | JournalLayout::Published),
                "missing published installer journal",
            )?;
            let (root, layout) = if live == JournalLayout::Absent {
                (&self.bootstrap, bootstrap)
            } else {
                (&self.live, live)
            };
            if layout == JournalLayout::Absent {
                return Ok(None);
            }
            let pin = pin_transaction_directory(root)?;
            let published = layout == JournalLayout::Published;
            let temporary = root.join(JOURNAL_TEMP);
            let interrupted = temporary.try_exists()?;
            if interrupted {
                drop(read_transaction_file(&temporary)?);
            }
            if published {
                let j: Journal =
                    serde_json::from_reader(read_transaction_file(&root.join(JOURNAL))?)?;
                j.validate()?;
                let work = self.work(&j.id)?;
                if root == &self.live {
                    j.check_work(&work)?;
                    return Ok(Some(j));
                }
                ensure(
                    j.phase == Phase::Cleaning
                        || (j.phase == Phase::Staging && !work.try_exists()?),
                    "inconsistent bootstrap journal",
                )?;
            }
            // Only empty directories and an interrupted first write can be
            // discarded without decoding a journal. No work tree is inferred.
            if interrupted {
                fs::remove_file(temporary)?;
            }
            if published {
                fs::remove_file(root.join(JOURNAL))?;
            }
            drop(pin);
            fs::remove_dir(root)?;
            Ok(None)
        }

        fn retire(&self, journal: &Journal) -> Result<i32> {
            ensure(
                journal.phase == Phase::Cleaning,
                "transaction is not ready for retirement",
            )?;
            let work = self.work(&journal.id)?;
            let mut reboot = false;
            if work.try_exists()? {
                journal.check_work(&work)?;
                reboot = remove_program_tree(&work)
                    .map_err(|e| Error::other(format!("remove transaction files: {e}")))?;
            }
            // Retire the public name *with* its durable cleanup journal.
            // A crash on either side is recognizable on the next invocation.
            publish(&self.live, &self.bootstrap, false)?;
            self.discover()?;
            Ok(if reboot { 3010 } else { 0 })
        }
    }

    fn delete_or_delay(path: &Path) -> Result<bool> {
        let directory = reject_link(path)?.is_dir();
        let result = if directory {
            fs::remove_dir(path)
        } else {
            fs::remove_file(path)
        };
        if let Err(error) = result {
            if !matches!(error.raw_os_error(), Some(5 | 32 | 145)) {
                return Err(error);
            }
            let path = win32_wide_path(path)?;
            // SAFETY: null destination schedules deletion, never replacement.
            if unsafe { MoveFileExW(path.as_ptr(), null(), MOVEFILE_DELAY_UNTIL_REBOOT) } == 0 {
                return Err(Error::last_os_error());
            }
            return Ok(true);
        }
        Ok(false)
    }

    fn remove_program_tree(path: &Path) -> Result<bool> {
        let mut reboot = false;
        if reject_link(path)?.is_dir() {
            for entry in fs::read_dir(path)? {
                reboot |= remove_program_tree(&entry?.path())?;
            }
        }
        Ok(delete_or_delay(path)? || reboot)
    }

    /// Only known records are ours. In particular neither "received" nor an
    /// arbitrary path named by a transfer record is ever a deletion target.
    fn purge_identity(data: &Path, node_root: Option<NodeRoot>) -> Result<()> {
        let guard = pin_machine_profile(data)?;
        for root in [data.join("node"), data.to_owned()] {
            if (node_root != Some(NodeRoot::Nested) && root != data) || !root.try_exists()? {
                continue;
            }
            ensure(reject_link(&root)?.is_dir(), "invalid identity root")?;
            for entry in fs::read_dir(&root)? {
                let path = entry?.path();
                let name = path.file_name().unwrap().to_string_lossy();
                if identity_record(
                    &name,
                    root == data,
                    root != data || node_root == Some(NodeRoot::Flat),
                ) && reject_link(&path)?.is_file()
                {
                    fs::remove_file(path)?;
                }
            }
            if root == data && node_root != Some(NodeRoot::Flat) {
                continue;
            }
            let tasks = root.join("file-tasks-v1");
            if tasks.try_exists()? && reject_link(&tasks)?.is_dir() {
                for entry in fs::read_dir(&tasks)? {
                    let path = entry?.path();
                    if reject_link(&path)?.is_file()
                        && matches!(
                            path.extension().and_then(|v| v.to_str()),
                            Some("json" | "sent")
                        )
                        && path.file_stem().and_then(|v| v.to_str()).is_some_and(|id| {
                            id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit())
                        })
                    {
                        fs::remove_file(path)?;
                    }
                }
                remove_if_empty(&tasks)?;
            }
            if root != data {
                remove_if_empty(&root)?;
            }
        }
        let logs = data.join("logs");
        for entry in fs::read_dir(&logs)? {
            let path = entry?.path();
            let name = path.file_name().unwrap().to_string_lossy();
            if reject_link(&path)?.is_file()
                && name.ends_with(".log")
                && (name.starts_with("service-runtime-") || name.starts_with("link-"))
            {
                fs::remove_file(path)?;
            }
        }
        drop(guard);
        remove_if_empty(&logs)?;
        remove_if_empty(&data.join("cli-staging"))?;
        remove_if_empty(data)
    }

    fn remove_if_empty(path: &Path) -> Result<()> {
        if path.try_exists()? && reject_link(path)?.is_dir() && fs::read_dir(path)?.next().is_none()
        {
            fs::remove_dir(path)?;
        }
        Ok(())
    }

    fn prior(
        paths: &Paths,
        id: String,
        incoming: Option<ReleaseManifest>,
        purge: bool,
    ) -> Result<Journal> {
        let uninstall = incoming.is_none();
        paths
            .validate_acl()
            .map_err(|e| Error::other(format!("verify program permissions: {e}")))?;
        let before = paths
            .state()
            .map_err(|e| Error::other(format!("verify service and registry: {e}")))?;
        let exists = paths.target.try_exists()?;
        let empty_target = exists && fs::read_dir(&paths.target)?.next().is_none();
        let mut inventory = Vec::new();
        let previous = if exists && !empty_target {
            // state() has already checked the exact service command, data
            // directory, LocalSystem account and registry ownership.
            let (release, files) = InstalledRelease::inspect(
                &paths.target,
                !uninstall && before.service.is_some() && before.arp.is_null(),
            )?;
            inventory = files;
            if let InstalledRelease::Managed(manifest) = &release {
                if uninstall || before.service.is_some() {
                    ensure(
                        manifest
                            .files
                            .iter()
                            .any(|entry| entry.path == HOST && inventory.contains(entry)),
                        "installed service host failed integrity check",
                    )?;
                }
                ensure(
                    before.arp.is_null() || before.arp["DisplayVersion"] == manifest.version,
                    "installed version does not match registration",
                )?;
            }
            Some(release)
        } else {
            ensure(
                !uninstall
                    && before.service.is_none()
                    && before.arp.is_null()
                    && before.tray.is_none()
                    && !before.shortcut
                    && before.toast_server.is_none(),
                "BlockedUntrustedPath: missing ownership manifest",
            )?;
            None
        };
        Ok(Journal {
            id,
            incoming,
            node_root: None,
            phase: Phase::Staging,
            target: paths.target.clone(),
            data: paths.data.clone(),
            before,
            after: None,
            previous,
            inventory,
            node: NodeIntent::Unconfigured,
            uninstall,
            purge,
            empty_target,
        })
    }

    pub(super) fn transaction(
        action: Action,
        data: Option<PathBuf>,
        failure: &mut i32,
    ) -> Result<i32> {
        ensure(cfg!(target_arch = "x86_64"), "x64 Windows required")?;
        let _lock = lock()?;
        let store = TransactionStore::new(&folder(CSIDL_PROGRAM_FILES)?);
        *failure = 4;
        let mut reboot = false;
        let pending = store
            .discover()
            .map_err(|e| Error::other(format!("discover installer transaction: {e}")))?;
        if let Some(mut journal) = pending {
            let recover = matches!(action, Action::Recover);
            ensure(
                recover || matches!(journal.phase, Phase::Staging | Phase::Cleaning),
                "pending installer recovery; run internal-installer recover",
            )?;
            let paths = Paths::new(
                store,
                &journal.id,
                journal.target.clone(),
                journal.data.clone(),
            )?;
            paths.validate_acl()?;
            let code = journal.finish(&paths)?;
            if recover {
                return Ok(code);
            }
            reboot = code == 3010;
            // Only interrupted preparation/cleanup can be retired inline.
            // A requested apply/uninstall must still run before reporting success.
        }
        *failure = 2;
        let (target, payload, allow, purge, quiet) = match action {
            Action::Recover => return Ok(0),
            Action::Apply {
                payload_dir,
                install_dir,
                allow_downgrade,
                quiet,
            } => {
                check_path(&payload_dir).map_err(|e| Error::other(format!("payload path: {e}")))?;
                let release = ReleaseManifest::read(&payload_dir)
                    .map_err(|e| Error::other(format!("read payload manifest: {e}")))?;
                release
                    .verify(&payload_dir, false)
                    .map_err(|e| Error::other(format!("verify payload: {e}")))?;
                let uninstaller = reject_link(&payload_dir.with_file_name(UNINSTALL))
                    .map_err(|e| Error::other(format!("inspect NSIS uninstaller: {e}")))?;
                ensure(
                    uninstaller.is_file() && uninstaller.len() > 0,
                    "missing NSIS uninstaller",
                )?;
                (
                    install_dir,
                    Some((payload_dir, release)),
                    allow_downgrade,
                    false,
                    quiet,
                )
            }
            Action::Uninstall {
                install_dir,
                purge_identity,
            } => (install_dir, None, false, purge_identity, false),
            Action::VerifyManifest { .. } => unreachable!(),
        };
        let data = data.ok_or_else(|| Error::other("--data-dir is required"))?;
        let id = transaction_id();
        let paths = Paths::new(
            TransactionStore::new(&folder(CSIDL_PROGRAM_FILES)?),
            &id,
            target,
            data,
        )
        .map_err(|e| Error::other(format!("check installer paths: {e}")))?;
        let mut journal = prior(&paths, id, payload.as_ref().map(|(_, m)| m.clone()), purge)
            .map_err(|e| Error::other(format!("inspect installed release: {e}")))?;
        if let Some((_, release)) = &payload {
            let mode = install_mode(
                journal
                    .previous
                    .as_ref()
                    .and_then(InstalledRelease::version),
                &release.version,
                paths.data.try_exists()?,
                true,
                allow,
            )?;
            ensure(
                !matches!(
                    mode,
                    InstallMode::BlockedDowngrade | InstallMode::BlockedUntrustedPath
                ),
                "blocked downgrade or untrusted target",
            )?;
            if !quiet {
                eprintln!("MioCube {:?}: {}", mode, release.version);
            }
        }
        *failure = 4;
        paths
            .store
            .begin(&journal)
            .map_err(|e| Error::other(format!("publish transaction: {e}")))?;
        let result = journal.apply(&paths, payload.as_ref().map(|(dir, m)| (dir.as_path(), m)));
        let committed = matches!(journal.phase, Phase::Verified | Phase::Committed);
        if let Err(error) = &result {
            eprintln!("MioCube {:?}: {error}", journal.phase);
        }
        let code = journal
            .finish(&paths)
            .map_err(|e| Error::other(format!("finish {:?}: {e}", journal.phase)))?;
        if !committed {
            *failure = 1;
            result?;
        }
        Ok(if reboot { 3010 } else { code })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        // The production descriptors require an elevated Windows token.
        fn workspace() -> Result<PathBuf> {
            let root = std::env::temp_dir().join(format!("miocube-test-{}", transaction_id()));
            create_transaction_directory(&root)?;
            Ok(root)
        }

        fn initial_journal(base: &Path) -> Journal {
            let manifest = ReleaseManifest {
                version: "1.0.0".into(),
                arch: "x64".into(),
                files: [
                    HOST,
                    CLI,
                    "wintun.dll",
                    "WINTUN-LICENSE.txt",
                    "media-runtime/miocube_ffmpeg_bridge.dll",
                    "media-runtime/avcodec-62.dll",
                    "media-runtime/avutil-60.dll",
                    "media-runtime/swscale-9.dll",
                    "media-runtime/swresample-6.dll",
                ]
                .into_iter()
                .map(|name| ReleaseFile {
                    path: name.into(),
                    size: 1,
                    sha256: "ab".repeat(32),
                })
                .collect(),
            };
            Journal {
                id: transaction_id(),
                incoming: Some(manifest),
                phase: Phase::Staging,
                target: base.join("MioCube"),
                data: base.join("state"),
                before: State {
                    service: None,
                    path: String::new(),
                    kind: "String".into(),
                    arp: Value::Null,
                    tray: None,
                    sas: None,
                    shortcut: false,
                    aumid: None,
                    activator: None,
                    toast_server: None,
                },
                previous: None,
                inventory: vec![],
                after: None,
                node: NodeIntent::Unconfigured,
                node_root: None,
                uninstall: false,
                purge: false,
                empty_target: false,
            }
        }

        #[test]
        fn protected_store_recovers_each_publication_and_retirement_gap() -> Result<()> {
            let base = workspace()?;
            let store = TransactionStore::new(&base);
            let mut journal = initial_journal(&base);
            create_transaction_directory(&store.bootstrap)?;
            let foreign = store.bootstrap.join("notes.txt");
            fs::write(&foreign, b"keep")?;
            assert!(store.discover().is_err());
            assert_eq!(fs::read(&foreign)?, b"keep");
            fs::remove_file(foreign)?;
            assert!(store.discover()?.is_none());
            for boundary in 0..3 {
                create_transaction_directory(&store.bootstrap)?;
                match boundary {
                    0 => (),
                    1 => create_transaction_file(&store.bootstrap.join(JOURNAL_TEMP))?
                        .write_all(b"{")?,
                    _ => save(&store.bootstrap.join(JOURNAL), &journal)?,
                }
                assert!(TransactionStore::new(&base).discover()?.is_none());
                assert!(store.discover()?.is_none());
            }
            store.begin(&journal)?;
            // Interrupted checkpoint: the published phase wins over a torn temp.
            create_transaction_file(&store.live.join(JOURNAL_TEMP))?.write_all(b"{")?;
            let pending = store.discover()?.unwrap();
            assert_eq!(pending.phase, Phase::Staging);
            assert!(store.retire(&pending).is_err());
            let work = store.work(&journal.id)?;
            create_transaction_directory(&work)?;
            drop(create_transaction_file(&work.join(RECOVERY))?);
            // After task removal the durable decision is cleanup only.
            journal.phase = Phase::Cleaning;
            store.checkpoint(&journal)?;
            let unknown = work.join("user.txt");
            fs::write(&unknown, b"keep")?;
            assert!(store.discover().is_err());
            assert!(work.join(RECOVERY).exists());
            assert_eq!(fs::read(&unknown)?, b"keep");
            fs::remove_file(unknown)?;
            let pending = TransactionStore::new(&base).discover()?.unwrap();
            assert_eq!(pending.phase.recovery(), Step::Cleanup);
            assert_eq!(store.retire(&pending)?, 0);
            assert!(!work.exists());
            for remove_last_journal in [false, true] {
                let mut next = initial_journal(&base);
                assert_ne!(work, store.work(&next.id)?);
                store.begin(&next)?;
                next.phase = Phase::Cleaning;
                store.checkpoint(&next)?;
                publish(&store.live, &store.bootstrap, false)?;
                if remove_last_journal {
                    fs::remove_file(store.bootstrap.join(JOURNAL))?;
                }
                assert!(store.discover()?.is_none());
                assert!(store.discover()?.is_none());
            }
            // A missing or unreadable *live* journal is never a bootstrap.
            store.begin(&initial_journal(&base))?;
            let path = store.live.join(JOURNAL);
            fs::write(&path, b"{")?;
            assert!(store.discover().is_err());
            assert!(path.exists());
            fs::remove_file(path)?;
            assert!(store.discover().is_err());
            assert!(store.live.exists());
            fs::remove_dir_all(base)
        }

        #[tokio::test]
        async fn paused_profile_is_retained_until_explicit_commit_then_can_start_fresh()
        -> Result<()> {
            use miocube_native::{native_client::NativeClient, native_network::NativeNetwork};
            use std::net::Ipv4Addr;

            let base = workspace()?;
            let data = base.join("profile");
            let node = data.join("node");
            let archive = base.join("backup.mio");
            let guard = pin_machine_profile(&data)?;
            let client = NativeClient::create(&node, Ipv4Addr::LOCALHOST)
                .await
                .unwrap();
            client
                .export_recovery_card_to(base.join("card"), Some("test-passphrase"))
                .await
                .unwrap();
            client.acknowledge_recovery_saved().await.unwrap();
            client
                .prepare_node_replacement(&archive, "protected local backup passphrase")
                .await
                .unwrap();
            drop(guard);
            let original = offline_node_id(&data)?.unwrap();
            let paused = NodeIntent::Down(None).bind(Some(&original))?;
            {
                let _guard = pin_machine_profile(&data)?;
                set_node_paused(&node, true)?;
            }
            assert_eq!(offline(&data)?, paused);
            let root = machine_node_root(&data)?;
            assert_eq!(root, Some(NodeRoot::Nested));
            assert!(!Phase::Committed.may_purge(true, false, true));
            assert!(!Phase::Rollback.may_purge(true, true, true));
            assert!(node.join("replacement.source").exists());
            assert!(Phase::Committed.may_purge(true, true, true));
            purge_identity(&data, root)?;
            assert!(!node.exists());
            assert!(archive.is_file());
            assert!(base.join("card").is_file());
            assert!(offline_node_id(&data)?.is_none());
            let guard = pin_machine_profile(&data)?;
            NativeNetwork::create(&node).await.unwrap().close().await;
            drop(guard);
            assert_ne!(offline_node_id(&data)?.unwrap(), original);
            fs::remove_dir_all(base)
        }

        #[tokio::test]
        async fn protected_purge_replays_without_reclassifying_profile_lookalikes() -> Result<()> {
            use miocube_native::native_client::NativeClient;
            use std::net::Ipv4Addr;

            let base = workspace()?;
            let data = base.join("profile");
            let node = data.join("node");
            let guard = pin_machine_profile(&data)?;
            let client = NativeClient::create(&node, Ipv4Addr::LOCALHOST)
                .await
                .unwrap();
            client
                .export_recovery_card_to(base.join("card"), Some("test-passphrase"))
                .await
                .unwrap();
            client.acknowledge_recovery_saved().await.unwrap();
            let progress = client.begin_admission_rotation(None).await.unwrap();
            client.close().await.unwrap();
            let generation = format!("rotation.material.{:016x}", progress.generation);
            assert!(node.join(&generation).is_file());
            let received = data.join("received");
            create_transaction_directory(&received)?;
            let keep = [
                received.join("node.key"),
                data.join(&generation),
                node.join("backup.zip"),
                node.join("rotation.material.zzzzzzzzzzzzzzzz"),
            ];
            for path in &keep {
                create_transaction_file(path)?.write_all(b"mine")?;
            }
            drop(guard);
            let scope = machine_node_root(&data)?;
            assert_eq!(scope, Some(NodeRoot::Nested));
            assert!(offline_node_id(&data)?.is_some());
            // Simulate interruption after deleting the key. Recovery must
            // use the committed scope, not require a still-openable identity.
            fs::remove_file(node.join("node.key"))?;
            let markers = [
                "replacement.retired",
                "replacement.source",
                "replacement.settings",
                "replacement.package",
                "replacement.restore",
                "replacement.precodes-stopped",
            ];
            for marker in markers {
                create_transaction_file(&node.join(marker))?.write_all(b"residue")?;
            }
            for _ in 0..2 {
                purge_identity(&data, scope)?;
                assert!(!node.join(&generation).exists());
                assert!(markers.iter().all(|marker| !node.join(marker).exists()));
                assert!(!node.join("node.key").exists());
                for path in &keep {
                    assert_eq!(fs::read(path)?, b"mine");
                }
            }
            fs::remove_dir_all(base)
        }
    }

    pub(super) fn launch(target: &Path) -> Result<i32> {
        check_target(target)?;
        let app = win32_wide_path(&target.join(HOST))?;
        let mut command: Vec<u16> = format!("\"{}\"\0", target.join(HOST).display())
            .encode_utf16()
            .collect();
        let cwd = win32_wide_path(target)?;
        // SAFETY: only use the shell's non-elevated primary token. Every owned
        // handle is closed, including both handles returned by process creation.
        unsafe {
            let shell = GetShellWindow();
            ensure(!shell.is_null(), "no interactive shell")?;
            let mut pid = 0;
            GetWindowThreadProcessId(shell, &mut pid);
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() {
                return Err(Error::last_os_error());
            }
            let _process = File::from_raw_handle(process);
            let mut token = null_mut();
            if OpenProcessToken(
                process,
                TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY,
                &mut token,
            ) == 0
            {
                return Err(Error::last_os_error());
            }
            let _token = File::from_raw_handle(token);
            let mut elevation = TOKEN_ELEVATION::default();
            let mut used = 0;
            if GetTokenInformation(
                token,
                TokenElevation,
                (&raw mut elevation).cast(),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut used,
            ) == 0
            {
                return Err(Error::last_os_error());
            }
            ensure(
                elevation.TokenIsElevated == 0,
                "refusing elevated companion",
            )?;
            let startup = STARTUPINFOW {
                cb: size_of::<STARTUPINFOW>() as u32,
                ..Default::default()
            };
            let mut child = PROCESS_INFORMATION::default();
            if CreateProcessWithTokenW(
                token,
                0,
                app.as_ptr(),
                command.as_mut_ptr(),
                0,
                null(),
                cwd.as_ptr(),
                &startup,
                &mut child,
            ) == 0
            {
                return Err(Error::last_os_error());
            }
            CloseHandle(child.hProcess);
            CloseHandle(child.hThread);
        }
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use serde_json::json;

    #[test]
    fn cli_status_binds_a_paused_identity_only_while_stopped() {
        use miocube_types::host_ipc::{
            LocalApiAccessTier, LocalApiHostMode, LocalApiResponse, LocalApiStage as Stage,
            LocalApiStatusDto,
        };

        let observe = |stage, node_id| {
            let response = LocalApiResponse::Status {
                snapshot: LocalApiStatusDto {
                    stage,
                    node_id,
                    host_mode: LocalApiHostMode::WindowsService,
                    access_tier: LocalApiAccessTier::Admin,
                    guest_phase: None,
                    run_id: None,
                    network_id: None,
                    operator: None,
                    alias: None,
                    active_services: vec![],
                    notifications: Default::default(),
                    pending_actions: vec![],
                },
            };
            let mut stdout = Vec::new();
            let exit = crate::output::Output::new(true, &mut stdout, &mut Vec::new())
                .response(&response, false)
                .unwrap();
            observe_status(exit as i32, &serde_json::from_slice(&stdout).unwrap())
        };
        let id = NodeId::from_bytes([1; 32]);
        let other = NodeId::from_bytes([2; 32]);
        let down = observe(Stage::Down, None).unwrap();
        let pending = NodeIntent::observed(down);
        assert!(pending.verify_host(down).is_err());
        assert!(pending.bind(None).is_err());
        let pinned = pending.bind(Some(&id.to_string())).unwrap();
        let pinned: NodeIntent = serde_json::from_value(json!(pinned)).unwrap();
        assert_eq!(pinned, NodeIntent::Down(Some(id)));
        assert!(pinned.bind(Some(&other.to_string())).is_err());
        pinned.verify_host(down).unwrap();
        pinned
            .verify_host(observe(Stage::Down, Some(id)).unwrap())
            .unwrap();
        assert!(
            pinned
                .verify_host(observe(Stage::Down, Some(other)).unwrap())
                .is_err()
        );
        let running = observe(Stage::Running, Some(id)).unwrap();
        assert!(pinned.verify_host(running).is_err());
        assert!(
            NodeIntent::observed(running)
                .bind(Some(&other.to_string()))
                .is_err()
        );
        let empty = NodeIntent::observed(observe(Stage::Unconfigured, None).unwrap());
        assert_eq!(empty.bind(None).unwrap(), NodeIntent::Unconfigured);
        assert!(empty.bind(Some(&id.to_string())).is_err());
        assert!(observe(Stage::Starting, None).is_err());
        assert!(observe(Stage::Pairing, None).is_err());
    }

    #[test]
    fn host_timeout_kills_and_reaps_child() -> Result<()> {
        const SLEEPER: &str = "MIOCUBE_TEST_INSTALLER_SLEEPER";
        if std::env::var_os(SLEEPER).is_some() {
            sleep(Duration::from_secs(60));
            return Ok(());
        }

        let mut child = Command::new(std::env::current_exe()?)
            .arg("host_timeout_kills_and_reaps_child")
            .env(SLEEPER, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let start = Instant::now();
        let error = wait_for_child(
            &mut child,
            "--repair-service",
            start + Duration::from_millis(200),
        )
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(error.to_string().contains("--repair-service timed out"));
        assert!(child.try_wait()?.is_some_and(|status| !status.success()));
        assert!(start.elapsed() < Duration::from_secs(5));
        Ok(())
    }

    #[test]
    fn timed_output_keeps_child_diagnostics() -> Result<()> {
        let output = timed_output(
            Command::new(std::env::current_exe()?).arg("--list"),
            "list tests",
            Duration::from_secs(5),
        )?;
        assert!(output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stdout)
                .contains("timed_output_keeps_child_diagnostics")
        );
        Ok(())
    }

    #[test]
    fn pre_nsis_rollback_uses_scm_even_if_registration_was_lost() -> Result<()> {
        let legacy = InstalledRelease::PreNsis;
        let stopped = Service {
            command: "MioCube-Onboarding.exe --service".into(),
            account: "LocalSystem".into(),
            start: "demand".into(),
            running: false,
        };
        assert_eq!(
            service_rollback(Some(&legacy), Some(&stopped))?,
            ServiceRollback::ReuseRegistration { start: "demand" }
        );
        assert_eq!(
            service_rollback(Some(&legacy), None)?,
            ServiceRollback::RecreateRegistration
        );
        let managed = InstalledRelease::Managed(ReleaseManifest {
            version: "1.0.0".into(),
            arch: "x64".into(),
            files: vec![],
        });
        assert_eq!(
            service_rollback(Some(&managed), Some(&stopped))?,
            ServiceRollback::RepairManaged
        );
        assert!(service_rollback(None, Some(&stopped)).is_err());
        Ok(())
    }

    #[test]
    fn optional_registration_strings_accept_null_missing_or_text_only() {
        let mut raw = json!({
            "service": null, "path": "", "kind": "String", "arp": null,
            "sas": null, "shortcut": false
        });
        let absent: State = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(absent.tray, None);
        assert_eq!(absent.aumid, None);
        assert_eq!(absent.activator, None);
        assert_eq!(absent.toast_server, None);
        for field in ["tray", "aumid", "activator", "toast_server"] {
            raw[field] = Value::Null;
            assert_eq!(
                serde_json::from_value::<State>(raw.clone()).unwrap(),
                absent
            );
            for invalid in [json!({}), json!([]), json!(["single"])] {
                raw[field] = invalid;
                assert!(
                    serde_json::from_value::<State>(raw.clone()).is_err(),
                    "{field}"
                );
            }
            raw[field] = Value::Null;
        }

        let command = r#""C:\Program Files\MioCube\MioCube-Onboarding.exe" --tray"#;
        let app = "MioCube.Desktop.Companion";
        let clsid = "{742484b1-611b-4db4-b0cf-0ecb8e3fba79}";
        raw["shortcut"] = true.into();
        raw["tray"] = command.into();
        raw["aumid"] = app.into();
        raw["activator"] = clsid.into();
        raw["toast_server"] = command.into();
        raw["sas"] = 0.into();
        let installed: State = serde_json::from_value(raw).unwrap();
        assert_eq!(installed.tray.as_deref(), Some(command));
        assert_eq!(installed.aumid.as_deref(), Some(app));
        assert_eq!(installed.activator.as_deref(), Some(clsid));
        assert_eq!(installed.toast_server.as_deref(), Some(command));
        assert_eq!(installed.sas, Some(0));
    }

    #[test]
    fn powershell_state_readers_never_return_an_empty_pipeline() {
        for reader in ["Read-ToastServer", "Read-LinkProperty", "Read-Raw"] {
            let body = STATE_READERS
                .split_once(&format!("function {reader}"))
                .unwrap()
                .1
                .split_once("\n}")
                .unwrap()
                .0;
            assert!(body.contains("return $null"), "{reader}");
        }
        for line in STATE_READERS.lines() {
            for value in line.to_ascii_lowercase().split("return").skip(1) {
                assert!(
                    value.trim_start().starts_with('$'),
                    "unexpected return: {line}"
                );
            }
        }
    }

    #[test]
    fn hidden_command_accepts_global_data_dir() {
        let help = crate::Cli::try_parse_from(["miocube", "--help"])
            .err()
            .unwrap()
            .to_string();
        assert!(!help.contains("internal-installer"));
        let cli = crate::Cli::try_parse_from([
            "miocube",
            "internal-installer",
            "apply",
            "--payload-dir",
            "stage",
            "--install-dir",
            "target",
            "--data-dir",
            "data",
            "--allow-downgrade=false",
            "--quiet",
        ])
        .unwrap();
        assert_eq!(cli.endpoint.data_dir, Some("data".into()));
        assert!(matches!(
            cli.command,
            crate::cli::Command::InternalInstaller(Action::Apply {
                allow_downgrade: false,
                quiet: true,
                ..
            })
        ));
    }

    #[test]
    fn purge_excludes_received_files_and_unmanaged_names() {
        for name in [
            "node.key",
            "service.paused",
            "replacement.source",
            "replacement.retired",
            "replacement.restore",
            "replacement.precodes-stopped",
            "replacement.settings",
            "replacement.package",
            "rotation.material.0123456789abcdef",
        ] {
            assert!(identity_record(name, false, true));
            assert!(identity_record(name, true, true));
            assert!(!identity_record(name, true, false));
        }
        assert!(identity_record("service-config.json", true, false));
        assert!(!identity_record("service-config.json", false, true));
        for name in [
            "received",
            "received/node.key",
            "my-data.txt",
            "backup.json",
            "rotation.material.0123456789abcdeg",
            "rotation.material.+123456789012345",
            "replacement.source.bak",
        ] {
            assert!(!identity_record(name, true, true));
        }
    }

    #[test]
    fn path_removes_only_the_added_entry() {
        let target = r"C:\Program Files\MioCube";
        let original = r"%SystemRoot%;C:\Tools;";
        let (added, owned) = machine_path(original, target, false, false);
        assert!(owned);
        assert_eq!(
            machine_path(&added, target, true, false),
            (added.clone(), true)
        );
        assert_eq!(machine_path(&added, target, true, true).0, original);
        let borrowed = format!("{original}\"{target}\\\"");
        assert_eq!(
            machine_path(&borrowed, target, false, false),
            (borrowed.clone(), false)
        );
        assert_eq!(machine_path(&borrowed, target, false, true).0, borrowed);
    }

    #[test]
    fn injected_failures_always_recover_from_last_durable_boundary() {
        use Step::*;
        for fault in [Stage, Stop, Switch, Register, Health, Integrate, Commit] {
            let mut phase = Phase::Staging;
            let result = apply_steps(&mut phase, |step, _| {
                if step == fault {
                    Err(Error::other("injected"))
                } else {
                    Ok(())
                }
            });
            assert_eq!(
                result.unwrap_err().to_string(),
                format!("{fault:?}: injected")
            );
            assert_eq!(
                phase.recovery(),
                match fault {
                    Stage => Cleanup,
                    Commit => Commit,
                    _ => Restore,
                }
            );
        }
    }
}

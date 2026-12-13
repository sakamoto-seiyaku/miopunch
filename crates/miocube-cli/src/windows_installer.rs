//! NSIS owns presentation and extraction. Only this process journals machine changes.
use std::{
    io::{Error, Result},
    path::PathBuf,
};

use clap::Subcommand;
use miocube_native::windows_service::config::install_plan::release::*;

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
fn identity_record(name: &str) -> bool {
    matches!(
        name,
        "node.host-lock"
            | "service-config.json"
            | "localapi-operator.json"
            | "desktop-stream-display-restore.json"
            | "audio_mute_restore.json"
            | "desktop-input.json"
            | "node.key"
            | "management.sqlite"
            | "management.sqlite-wal"
            | "management.sqlite-shm"
            | "management.sqlite-journal"
            | "network.anchor"
            | "genesis.credential"
            | "admission.secret"
            | "admission.material"
            | "join.invitation"
            | "credential.custody"
            | "credential.custody-check"
            | "client.invitation"
            | "client.file-receive-folder"
            | "device.operations"
            | "services.records"
            | "services.guest-invitation"
            | "client.recovery-save"
            | "recovery.binding"
            | "resources.json"
            | "maintenance.contacts.json"
            | "device-names.json"
            | "member.contacts.json"
            | "serve.json"
            | "receive-dir.json"
    )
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
        perform(step, next)?;
        *phase = next;
    }
    Ok(())
}

#[cfg(windows)]
mod machine {
    use super::*;
    use miocube_native::windows_service::{
        DEFAULT_SERVICE_NAME, ServiceConfig,
        config::win32_wide_path,
        scm::{ServiceProcessStatus, try_query_service_process_status},
    };
    use serde::{Deserialize, Serialize};
    use serde_json::{Value, json};
    use std::{
        ffi::OsString,
        fs::{self, File},
        io::{ErrorKind, Write},
        os::windows::{ffi::OsStringExt, io::FromRawHandle, process::CommandExt},
        path::Path,
        process::Command,
        ptr::{null, null_mut},
        thread::sleep,
        time::{Duration, Instant},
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

    const JOURNAL: &str = "transaction.json";
    const RECOVERY: &str = "recover.exe";
    const OLD: &str = "previous";
    const NEW: &str = "staged";
    const TASK: &str = "MioCube Installer Recovery";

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
        fs::create_dir_all(to.parent().unwrap())?;
        let mut source = File::open(from)?;
        let mut dest = File::create_new(to)?;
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
function Get-Companions {
    Get-CimInstance Win32_Process -Filter "Name='MioCube-Onboarding.exe'" | Where-Object {
        $_.ExecutablePath -eq $exe -and $_.SessionId -ne 0 -and
        $_.CommandLine -notmatch '\s--(desktop-agent|service|standalone)(\s|$)'
    }
}
function Read-Raw($key, $value) {
    $k = $lm.OpenSubKey($key)
    if ($k) { try { $k.GetValue($value, $null, 'DoNotExpandEnvironmentNames') } finally { $k.Dispose() } }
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
        target: PathBuf,
        data: PathBuf,
        work: PathBuf,
        link: PathBuf,
    }

    impl Paths {
        fn new(target: PathBuf, data: PathBuf) -> Result<Self> {
            check_target(&target)?;
            ensure(
                data == folder(CSIDL_COMMON_APPDATA)?.join("MioCube"),
                "unexpected identity directory",
            )?;
            let work = folder(CSIDL_PROGRAM_FILES)?.join("MioCube.install");
            let link = folder(CSIDL_COMMON_PROGRAMS)?.join("MioCube.lnk");
            for path in [&data, &work, &link] {
                check_path(path)?;
            }
            Ok(Self {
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
                .arg(format!("{PRELUDE}\n{script}"))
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
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct Service {
        command: String,
        account: String,
        start: String,
        running: bool,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct State {
        service: Option<Service>,
        path: String,
        kind: String,
        arp: Value,
        tray: Option<String>,
        sas: Option<u32>,
        shortcut: bool,
    }

    impl Paths {
        fn state(&self) -> Result<State> {
            let raw = self.ps(r#"
$s = Get-CimInstance Win32_Service -Filter "Name='MioCubeHostService'"
$svc = $null
if ($s) {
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
@{service=$svc; path=(Read-Raw $environment 'Path'); kind=$kind; arp=$values;
  tray=(Read-Raw $run 'MioCube'); sas=(Read-Raw $policy 'SoftwareSASGeneration');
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
$sas = Read-Raw $policy 'SoftwareSASGeneration'
if ($sas -ne $v.sas) {
    if ($sas -ne $j.before.sas) { throw 'SAS policy changed concurrently' }
    Put $policy 'SoftwareSASGeneration' $v.sas 'DWord'
}
if ($v.shortcut) {
    $lnk = (New-Object -ComObject WScript.Shell).CreateShortcut($link)
    $lnk.TargetPath = $exe
    $lnk.WorkingDirectory = $target
    $lnk.Save()
    Set-ProgramAcl $link
} elseif (Test-Path -LiteralPath $link) {
    if ((New-Object -ComObject WScript.Shell).CreateShortcut($link).TargetPath -ne $exe) {
        throw 'Shortcut ownership changed'
    }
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
            let status = Command::new(system.join("sc.exe"))
                .current_dir(system)
                .args([verb, DEFAULT_SERVICE_NAME])
                .args(extra)
                .creation_flags(CREATE_NO_WINDOW)
                .status()?;
            ensure(status.success(), &format!("sc {verb} failed: {status}"))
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
            let result = Command::new(self.target.join(HOST))
                .current_dir(&self.target)
                .args([flag, "--data-dir"])
                .arg(&self.data)
                .status()?;
            ensure(result.success(), &format!("{flag} failed: {result}"))?;
            if flag == "--uninstall-service" {
                wait_for_service(true)?;
            }
            Ok(())
        }

        fn restore_start(&self, service: &Service) -> Result<()> {
            if service.running {
                self.sc("start", &[])?;
            }
            if service.start != "auto" {
                self.sc("config", &["start=", &service.start])?;
            }
            Ok(())
        }

        fn verify(&self, expected: &State, id: Option<&str>) -> Result<()> {
            if expected.service.as_ref().is_some_and(|s| s.running) {
                online(&self.target.join(CLI), Some(id))?;
            } else {
                ensure(
                    offline_node_id(&self.data)?.as_deref() == id,
                    "offline node ID changed",
                )?;
            }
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

    fn online(cli: &Path, expected: Option<Option<&str>>) -> Result<Option<String>> {
        let start = Instant::now();
        loop {
            let result = Command::new(cli)
                .args(["status", "--service-name", DEFAULT_SERVICE_NAME, "--json"])
                .creation_flags(CREATE_NO_WINDOW)
                .output()?;
            if let Ok(value) = serde_json::from_slice::<Value>(&result.stdout)
                && value["snapshot"]["stage"] != "starting"
            {
                let observed = value["snapshot"]["node_id"].as_str();
                let id = expected.unwrap_or(observed);
                ensure(
                    verify_status(result.status.code().unwrap_or(-1), &value, id),
                    "service status or configured node ID mismatch",
                )?;
                return Ok(observed.map(str::to_owned));
            }
            ensure(
                start.elapsed() < Duration::from_secs(25),
                "service status timed out",
            )?;
            sleep(Duration::from_millis(250));
        }
    }

    #[derive(Serialize, Deserialize)]
    struct Journal {
        phase: Phase,
        target: PathBuf,
        data: PathBuf,
        before: State,
        after: Option<State>,
        previous: Option<ReleaseManifest>,
        inventory: Vec<ReleaseFile>,
        node: Option<String>,
        uninstall: bool,
        purge: bool,
        empty_target: bool,
    }

    impl Journal {
        fn checkpoint(&mut self, paths: &Paths, phase: Phase) -> Result<()> {
            let previous = self.phase;
            self.phase = phase;
            if let Err(error) = save(&paths.work.join(JOURNAL), self) {
                self.phase = previous;
                return Err(error);
            }
            Ok(())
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
                        paths.arm()?;
                        if let Some((source, release)) = payload {
                            fs::create_dir(&staged)?;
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
                        self.after = Some(paths.desired(&self.before, payload.map(|(_, r)| r))?);
                        paths.validate_acl()?;
                    }
                    Step::Stop => {
                        paths.stop()?;
                        ensure(
                            offline_node_id(&self.data)? == self.node,
                            "identity changed before file switch",
                        )?;
                        self.verify_backup(paths)?;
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
                            paths.restore_start(
                                self.after.as_ref().unwrap().service.as_ref().unwrap(),
                            )?;
                        }
                    }
                    Step::Health => {
                        if self
                            .after
                            .as_ref()
                            .unwrap()
                            .service
                            .as_ref()
                            .is_some_and(|s| s.running)
                        {
                            online(&paths.target.join(CLI), Some(self.node.as_deref()))?;
                        } else {
                            ensure(
                                offline_node_id(&paths.data)? == self.node,
                                "offline identity mismatch",
                            )?;
                        }
                    }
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
            let current = paths.state()?;
            if files == FileRollback::KeepOriginal && current == self.before {
                self.verify_backup(paths)?;
                return paths.verify(&self.before, self.node.as_deref());
            }
            paths.stop()?;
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
                paths.host("--repair-service")?;
                paths.restore_start(service)?;
            }
            paths.integrate(self.after.as_ref().unwrap(), &self.before)?;
            paths.verify(&self.before, self.node.as_deref())
        }

        fn verify_backup(&self, paths: &Paths) -> Result<()> {
            if let Some(manifest) = &self.previous {
                ensure(
                    manifest.inventory(&paths.target, true)? == self.inventory,
                    "incomplete restoration",
                )?;
            } else {
                ensure(
                    paths.target.try_exists()? == self.empty_target,
                    "unexpected program directory",
                )?;
            }
            Ok(())
        }

        fn finish(&mut self, paths: &Paths) -> Result<i32> {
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
            let mut reboot = false;
            for name in [OLD, NEW, "discard"] {
                let tree = paths.work.join(name);
                if tree.try_exists()? {
                    reboot |= remove_program_tree(&tree)?;
                }
            }
            if self
                .phase
                .may_purge(self.uninstall, self.purge, self.previous.is_some())
                && paths.data.try_exists()?
            {
                ensure(
                    paths.state()?.service.is_none(),
                    "service reappeared during purge",
                )?;
                purge_identity(&paths.data)?;
            }
            paths.disarm()?;
            for name in [
                "registration.json",
                "registration.tmp",
                "transaction.tmp",
                RECOVERY,
            ] {
                let file = paths.work.join(name);
                if file.try_exists()? {
                    reboot |= delete_or_delay(&file)?;
                }
            }
            fs::remove_file(paths.work.join(JOURNAL))?;
            if reboot {
                // Paths in pending rename operations must remain stable.
                delete_or_delay(&paths.work)?;
                return Ok(3010);
            }
            fs::remove_dir(&paths.work)?;
            Ok(0)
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
    fn purge_identity(data: &Path) -> Result<()> {
        let guard = pin_machine_profile(data)?;
        for root in [data.join("node"), data.to_owned()] {
            if !root.try_exists()? {
                continue;
            }
            for entry in fs::read_dir(&root)? {
                let path = entry?.path();
                let name = path.file_name().unwrap().to_string_lossy();
                if reject_link(&path)?.is_file() && identity_record(&name) {
                    fs::remove_file(path)?;
                }
            }
            let tasks = root.join("file-tasks-v1");
            if tasks.try_exists()? {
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

    fn prior(paths: &Paths, uninstall: bool, purge: bool) -> Result<Journal> {
        paths.validate_acl()?;
        let before = paths.state()?;
        let exists = paths.target.try_exists()?;
        let empty_target = exists && fs::read_dir(&paths.target)?.next().is_none();
        let mut inventory = Vec::new();
        let previous = if exists && !empty_target {
            let release = ReleaseManifest::read(&paths.target)?;
            inventory = release.inventory(&paths.target, true)?;
            if uninstall || before.service.is_some() {
                ensure(
                    release
                        .files
                        .iter()
                        .any(|entry| entry.path == HOST && inventory.contains(entry)),
                    "installed service host failed integrity check",
                )?;
            }
            ensure(
                before.arp.is_null() || before.arp["DisplayVersion"] == release.version,
                "installed version does not match registration",
            )?;
            Some(release)
        } else {
            ensure(
                !uninstall
                    && before.service.is_none()
                    && before.arp.is_null()
                    && before.tray.is_none()
                    && !before.shortcut,
                "BlockedUntrustedPath: missing ownership manifest",
            )?;
            None
        };
        Ok(Journal {
            phase: Phase::Staging,
            target: paths.target.clone(),
            data: paths.data.clone(),
            before,
            after: None,
            previous,
            inventory,
            node: None,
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
        let work = folder(CSIDL_PROGRAM_FILES)?.join("MioCube.install");
        check_path(&work)?;
        let (target, payload, allow, purge, quiet) = match action {
            Action::Recover => {
                *failure = 4;
                if !work.try_exists()? {
                    return Ok(0);
                }
                check_path(&work.join(JOURNAL))?;
                let mut journal: Journal = serde_json::from_slice(&fs::read(work.join(JOURNAL))?)?;
                let paths = Paths::new(journal.target.clone(), journal.data.clone())?;
                paths.validate_acl()?;
                return journal.finish(&paths);
            }
            Action::Apply {
                payload_dir,
                install_dir,
                allow_downgrade,
                quiet,
            } => {
                check_path(&payload_dir)?;
                let release = ReleaseManifest::read(&payload_dir)?;
                release.verify(&payload_dir, false)?;
                let uninstaller = reject_link(&payload_dir.with_file_name(UNINSTALL))?;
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
        let paths = Paths::new(target, data)?;
        if work.try_exists()? {
            *failure = 4;
            return Err(Error::other(
                "pending installer recovery; run internal-installer recover",
            ));
        }
        let mut journal = prior(&paths, payload.is_none(), purge)?;
        if let Some((_, release)) = &payload {
            let mode = install_mode(
                journal.previous.as_ref().map(|m| m.version.as_str()),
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
        journal.node = if journal.before.service.as_ref().is_some_and(|s| s.running) {
            online(&std::env::current_exe()?, None)?
        } else {
            offline_node_id(&paths.data)?
        };
        create_transaction_directory(&work)?;
        if let Err(error) = journal.checkpoint(&paths, Phase::Staging) {
            let _ = fs::remove_dir(&work);
            return Err(error);
        }
        *failure = 4;
        let result = journal.apply(&paths, payload.as_ref().map(|(dir, m)| (dir.as_path(), m)));
        let committed = matches!(journal.phase, Phase::Verified | Phase::Committed);
        if let Err(error) = &result {
            eprintln!("MioCube {:?}: {error}", journal.phase);
        }
        let code = journal.finish(&paths)?;
        if !committed {
            *failure = 1;
            result?;
        }
        Ok(code)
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
        assert!(identity_record("node.key"));
        assert!(identity_record("service-config.json"));
        for name in [
            "received",
            "received/node.key",
            "my-data.txt",
            "backup.json",
        ] {
            assert!(!identity_record(name));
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
            assert!(result.is_err());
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

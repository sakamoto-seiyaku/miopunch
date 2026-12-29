//! Remote tmux server operations.
//!
//! When `TerminalProvider::directory` is empty (production default), operations
//! connect directly to the user's default `tmux` server (or inside the selected
//! WSL distribution on Windows). A non-empty absolute `directory` selects an
//! isolated socket/config directory for tests.
use crate::{
    native_client::ClientError,
    terminal::{self, TerminalInput, TerminalProvider},
};
use miocube_types::host_ipc::TerminalEnvironmentsDto;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex as StdMutex, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
#[cfg(not(windows))]
use std::process::Stdio;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::{Mutex, OwnedMutexGuard},
};
#[cfg(not(windows))]
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio_util::sync::CancellationToken;

#[cfg(not(windows))]
type ProcessChild = Child;
#[cfg(not(windows))]
pub(crate) type ControlInput = ChildStdin;
#[cfg(not(windows))]
pub(crate) type ControlOutput = ChildStdout;
#[cfg(not(windows))]
type BackendCommand = Command;

#[cfg(windows)]
type ProcessChild = crate::terminal_wsl_win::WslChild;
#[cfg(windows)]
pub(crate) type ControlInput = crate::terminal_wsl_win::WslStdin;
#[cfg(windows)]
pub(crate) type ControlOutput = crate::terminal_wsl_win::WslStdout;
#[cfg(windows)]
type BackendCommand = crate::terminal_wsl_win::WslCommand;

const COMMAND_BUDGET: Duration = Duration::from_secs(5);
const CANCEL_DETACH_BUDGET: Duration = Duration::from_secs(1);
const KILL_BUDGET: Duration = Duration::from_secs(1);
const MAX_CONTROL_LINE: usize = 128 * 1024;
const MAX_CLOSE_DRAIN: u64 = 2 * 1024 * 1024;
// tmux 3.3a's command parser overflows its yacc stack with one argument
// per byte of a valid 16 KiB record. Keep each command's argument count
// small while preserving byte order and the public record size.
const INPUT_COMMAND_BYTES: usize = 1024;

// Report the guest identity before exec, without mixing it with tmux records.
// The start time distinguishes this process from a reused PID.
#[cfg(windows)]
const WSL_ATTACH: &str = r#"
set -eu
report_identity() {
    IFS= read -r stat < "/proc/$$/stat"
    set -- ${stat##*) }
    printf 'mio-tmux-client %s %s\n' "$$" "${20}"
}
report_identity
unset TMUX
exec tmux "$@"
"#;

#[cfg(windows)]
const WSL_SETTLE: &str = r#"
import os
import select
import signal
import sys

pid, start = map(int, sys.argv[1:])
try:
    fd = os.pidfd_open(pid)
except ProcessLookupError:
    sys.exit(0)

# Open the pidfd before checking the start time, so neither signal can
# hit a different process even if the numeric PID is subsequently reused.
try:
    with open(f"/proc/{pid}/stat", "rb") as stat:
        fields = stat.read().rsplit(b") ", 1)[1].split()
except FileNotFoundError:
    sys.exit(0)
if int(fields[19]) != start:
    sys.exit(0)

poll = select.poll()
poll.register(fd, select.POLLIN)
for sig, wait_ms in ((signal.SIGTERM, 100), (signal.SIGKILL, 500)):
    try:
        signal.pidfd_send_signal(fd, sig)
    except ProcessLookupError:
        sys.exit(0)
    if any(events & select.POLLIN for _, events in poll.poll(wait_ms)):
        sys.exit(0)
sys.exit(1)
"#;

#[cfg(windows)]
struct GuestClient {
    pid: u32,
    start: u64,
}

#[cfg(windows)]
impl GuestClient {
    async fn read(output: &mut BufReader<ControlOutput>) -> Result<Self, ClientError> {
        let mut line = Vec::new();
        output.take(64).read_until(b'\n', &mut line).await?;
        let identity = line
            .strip_prefix(b"mio-tmux-client ")
            .and_then(|line| line.strip_suffix(b"\n"))
            .ok_or("missing WSL terminal client identity")?;
        let (pid, start) = std::str::from_utf8(identity)?
            .split_once(' ')
            .ok_or("invalid WSL terminal client identity")?;
        let pid = pid.parse::<u32>()?;
        if !(2..=i32::MAX as u32).contains(&pid) {
            return Err("invalid WSL terminal client PID".into());
        }
        Ok(Self {
            pid,
            start: start.parse()?,
        })
    }

    async fn settle(&self, backend: &Tmux) -> Result<(), ClientError> {
        // The emergency path needs guest pidfd support. Without it, leave
        // ownership unresolved rather than signal a possibly reused PID.
        let python = if backend.is_isolated() {
            "/usr/bin/python3"
        } else {
            "python3"
        };
        let mut command = backend.command(python)?;
        command.args([
            "-I",
            "-S",
            "-c",
            WSL_SETTLE,
            &self.pid.to_string(),
            &self.start.to_string(),
        ]);
        if !Tmux::output(command, &CancellationToken::new()).await?.0 {
            return Err("WSL terminal guest settlement unproven".into());
        }
        Ok(())
    }
}

// Use the shorter budget if cancellation arrives after the operation starts.
async fn detach_budget<T>(
    cancel: &CancellationToken,
    operation: impl std::future::Future<Output = T>,
) -> Result<T, tokio::time::error::Elapsed> {
    tokio::pin!(operation);
    tokio::time::timeout(COMMAND_BUDGET, async {
        tokio::select! { biased;
            _ = cancel.cancelled() => tokio::time::timeout(CANCEL_DETACH_BUDGET, &mut operation).await,
            result = &mut operation => Ok(result),
        }
    })
    .await?
}

pub(crate) struct ProvisionalWorkspace {
    backend: Arc<Tmux>,
    name: String,
    submitted: bool,
    acknowledged: bool,
}

impl ProvisionalWorkspace {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub async fn settle(mut self, acknowledged: bool) -> Result<(), ClientError> {
        // Preserve the handoff even if this future is dropped while waiting
        // behind another serialized tmux operation.
        self.acknowledged = acknowledged;
        let result = self.backend.settle_creation(&self.name, acknowledged).await;
        self.name.clear();
        result
    }
}

impl Drop for ProvisionalWorkspace {
    fn drop(&mut self) {
        if !self.submitted {
            // Before new-session there is only an in-memory slot to release.
            self.backend.release_slot(&self.name);
        } else if !self.name.is_empty() {
            // Normally serve awaits settlement before releasing its operation.
            // A dropped provider future must not abandon the same obligation.
            let backend = self.backend.clone();
            let name = std::mem::take(&mut self.name);
            let acknowledged = self.acknowledged;
            tokio::spawn(async move {
                if let Err(error) = backend.settle_creation(&name, acknowledged).await {
                    eprintln!("TERMINAL_CREATE_CLEANUP {error}");
                }
            });
        }
    }
}

/// Keep Create settlement serialized with the first attachment for as long
/// as it might still adopt this workspace. Dropping this guard without Ready
/// leaves the provisional slot for Create to settle.
pub(crate) struct PendingAttachment {
    backend: Arc<Tmux>,
    workspace: String,
    _operation: OwnedMutexGuard<()>,
}

impl PendingAttachment {
    pub(crate) fn ready(self) {
        self.backend.release_slot(&self.workspace);
    }
}

#[derive(Default)]
struct WorkspaceOperations {
    gates: BTreeMap<String, Weak<Mutex<()>>>,
    provisional: BTreeSet<String>,
    unnamed_in_flight: usize,
}

struct UnnamedReservation<'a> {
    backend: &'a Tmux,
    active: bool,
}

impl<'a> UnnamedReservation<'a> {
    fn promote(mut self, workspace: &str) {
        let mut operations = self.backend.operations.lock().unwrap();
        if self.active {
            operations.unnamed_in_flight = operations.unnamed_in_flight.saturating_sub(1);
            self.active = false;
        }
        operations.provisional.insert(workspace.to_owned());
    }
}

impl Drop for UnnamedReservation<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut operations = self.backend.operations.lock().unwrap();
            operations.unnamed_in_flight = operations.unnamed_in_flight.saturating_sub(1);
            self.active = false;
        }
    }
}

pub(crate) struct Tmux {
    pub configuration: TerminalProvider,
    operations: StdMutex<WorkspaceOperations>,
    unnamed_create: Mutex<()>,
    pub live_clients: AtomicUsize,
    pub cleanup_unknown: AtomicBool,
}

impl Tmux {
    fn new(configuration: TerminalProvider) -> Self {
        Self {
            configuration,
            operations: StdMutex::default(),
            unnamed_create: Mutex::new(()),
            live_clients: AtomicUsize::new(0),
            cleanup_unknown: AtomicBool::new(false),
        }
    }

    fn is_isolated(&self) -> bool {
        !self.configuration.directory.is_empty()
    }

    pub async fn environments_dto(
        preferred_distribution: Option<&str>,
    ) -> Result<TerminalEnvironmentsDto, ClientError> {
        #[cfg(windows)]
        {
            let active_user_session = crate::terminal_wsl_win::has_active_user_session();
            if !active_user_session {
                return Ok(TerminalEnvironmentsDto {
                    platform: "windows_wsl".into(),
                    distributions: Vec::new(),
                    tmux_available: false,
                    version: None,
                    active_user_session: false,
                });
            }
            let cancel = CancellationToken::new();
            let distributions = match crate::terminal_wsl_win::list_distributions(&cancel).await {
                Ok(distributions) => distributions,
                Err(_) => {
                    return Ok(TerminalEnvironmentsDto {
                        platform: "windows_wsl".into(),
                        distributions: Vec::new(),
                        tmux_available: false,
                        version: None,
                        active_user_session: true,
                    });
                }
            };
            let probe_distro = preferred_distribution
                .filter(|name| distributions.iter().any(|item| item == name))
                .or_else(|| distributions.first().map(String::as_str))
                .map(str::to_owned);
            let (tmux_available, version) = if let Some(distro) = probe_distro {
                let backend = Self::new(TerminalProvider {
                    directory: String::new(),
                    distribution: Some(distro),
                });
                match backend.command("tmux") {
                    Ok(mut command) => {
                        command.arg("-V");
                        match Self::output(command, &cancel).await {
                            Ok((true, bytes, _)) if bytes.starts_with(b"tmux ") => {
                                (true, Some(String::from_utf8_lossy(&bytes).trim().to_owned()))
                            }
                            _ => (false, None),
                        }
                    }
                    Err(_) => (false, None),
                }
            } else {
                (false, None)
            };
            return Ok(TerminalEnvironmentsDto {
                platform: "windows_wsl".into(),
                distributions,
                tmux_available,
                version,
                active_user_session: true,
            });
        }
        #[cfg(target_os = "linux")]
        {
            let _ = preferred_distribution;
            let backend = Self::new(TerminalProvider {
                directory: String::new(),
                distribution: None,
            });
            let mut command = backend.command("tmux")?;
            command.arg("-V");
            let (tmux_available, version) =
                match Self::output(command, &CancellationToken::new()).await {
                    Ok((true, bytes, _)) if bytes.starts_with(b"tmux ") => {
                        (true, Some(String::from_utf8_lossy(&bytes).trim().to_owned()))
                    }
                    _ => (false, None),
                };
            return Ok(TerminalEnvironmentsDto {
                platform: "linux".into(),
                distributions: Vec::new(),
                tmux_available,
                version,
                active_user_session: true,
            });
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let _ = preferred_distribution;
            Ok(TerminalEnvironmentsDto {
                platform: "unsupported".into(),
                distributions: Vec::new(),
                tmux_available: false,
                version: None,
                active_user_session: false,
            })
        }
    }

    pub async fn environments() -> Result<serde_json::Value, ClientError> {
        #[cfg(windows)]
        {
            let active_user_session = crate::terminal_wsl_win::has_active_user_session();
            let names = crate::terminal_wsl_win::list_distributions(&CancellationToken::new()).await?;
            return Ok(serde_json::json!({
                "platform": "windows_wsl",
                "distributions": names,
                "active_user_session": active_user_session,
                "runtime_probed": false,
                "automatic_install": false,
            }));
        }
        #[cfg(target_os = "linux")]
        {
            let backend = Self::new(TerminalProvider {
                directory: String::new(),
                distribution: None,
            });
            let mut command = backend.command("tmux")?;
            command.arg("-V");
            let (ok, bytes, _) = Self::output(command, &CancellationToken::new()).await?;
            return Ok(serde_json::json!({
                "platform": "linux",
                "tmux_available": ok && bytes.starts_with(b"tmux "),
                "version": String::from_utf8(bytes)?.trim(),
                "active_user_session": true,
                "automatic_install": false,
            }));
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        Ok(serde_json::json!({
            "platform": "unsupported",
            "provider_available": false,
            "active_user_session": false,
            "automatic_install": false,
        }))
    }

    fn command(&self, executable: &str) -> Result<BackendCommand, ClientError> {
        #[cfg(windows)]
        {
            let distribution = self
                .configuration
                .distribution
                .as_ref()
                .ok_or("WSL distribution required")?;
            let mut command = crate::terminal_wsl_win::WslCommand::new();
            if self.is_isolated() {
                // Isolated test mode clears Linux environment so no user startup/history is consulted.
                command.args([
                    "--distribution",
                    distribution.as_str(),
                    "--exec",
                    "/usr/bin/env",
                    "-i",
                    "PATH=/usr/local/bin:/usr/bin:/bin",
                    "LANG=C.UTF-8",
                    "TERM=xterm-256color",
                    "SHELL=/bin/bash",
                    "HISTFILE=/dev/null",
                    executable,
                ]);
            } else {
                // Production mode connects to the user's normal WSL environment.
                command.args(["--distribution", distribution.as_str(), "--", executable]);
            }
            Ok(command)
        }
        #[cfg(not(windows))]
        {
            if self.configuration.distribution.is_some() || !cfg!(target_os = "linux") {
                return Err("terminal provider requires Linux or selected Windows WSL".into());
            }
            let mut command = Command::new(executable);
            if self.is_isolated() {
                command
                    .env_clear()
                    .env("PATH", "/usr/local/bin:/usr/bin:/bin")
                    .env("LANG", "C.UTF-8")
                    .env("TERM", "xterm-256color")
                    .env("SHELL", "/bin/bash")
                    .env("HISTFILE", "/dev/null");
            } else {
                // Production mode inherits user HOME/USER/PATH/LANG/SHELL/TMUX_TMPDIR.
                // Remove TMUX to avoid nested-tmux refusal if launched from inside tmux.
                command.env_remove("TMUX");
                if std::env::var_os("TERM").is_none_or(|value| value.is_empty()) {
                    command.env("TERM", "xterm-256color");
                }
            }
            command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            Ok(command)
        }
    }

    fn tmux(&self) -> Result<BackendCommand, ClientError> {
        let binary = if self.is_isolated() {
            "/usr/bin/tmux"
        } else {
            "tmux"
        };
        let mut command = self.command(binary)?;
        if self.is_isolated() {
            command.args([
                "-S",
                &self.socket(),
                "-f",
                &format!("{}/tmux.conf", self.configuration.directory),
            ]);
        }
        Ok(command)
    }

    fn socket(&self) -> String {
        format!("{}/server.sock", self.configuration.directory)
    }

    #[cfg(windows)]
    async fn output(
        command: BackendCommand,
        cancel: &CancellationToken,
    ) -> Result<(bool, Vec<u8>, Vec<u8>), ClientError> {
        crate::terminal_wsl_win::output(command, cancel, MAX_CONTROL_LINE, COMMAND_BUDGET).await
    }

    #[cfg(not(windows))]
    async fn output(
        mut command: BackendCommand,
        cancel: &CancellationToken,
    ) -> Result<(bool, Vec<u8>, Vec<u8>), ClientError> {
        if cancel.is_cancelled() {
            return Err("terminal operation cancelled".into());
        }
        let mut child = command.spawn()?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or("tmux stdout missing")?
            .take(MAX_CONTROL_LINE as u64 + 1);
        let mut stderr = child
            .stderr
            .take()
            .ok_or("tmux stderr missing")?
            .take(MAX_CONTROL_LINE as u64 + 1);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let result = tokio::time::timeout(COMMAND_BUDGET, async {
            tokio::select! { biased;
            _ = cancel.cancelled() => Err(std::io::Error::other("terminal operation cancelled")),
            result = async {
            let (status, _, _) = tokio::try_join!(child.wait(), stdout.read_to_end(&mut out), stderr.read_to_end(&mut err))?;
            Ok::<_, std::io::Error>(status)
            } => result,
            }
        }).await;
        match result {
            Ok(Ok(status)) if out.len() <= MAX_CONTROL_LINE && err.len() <= MAX_CONTROL_LINE => {
                Ok((status.success(), out, err))
            }
            _ => {
                let _ = child.start_kill();
                let joined = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
                if !matches!(joined, Ok(Ok(_))) {
                    return Err("tmux command owner did not settle".into());
                }
                Err("tmux command failed or exceeded bounded output/deadline".into())
            }
        }
    }

    pub async fn configure(
        configuration: TerminalProvider,
        owner: String,
    ) -> Result<Arc<Self>, ClientError> {
        let path = &configuration.directory;
        if configuration.distribution.as_ref().is_some_and(|name| {
            name.is_empty() || name.len() > 128 || name.chars().any(char::is_control)
        }) {
            return Err("invalid WSL distribution".into());
        }
        let isolated = !path.is_empty();
        if isolated
            && (!path.starts_with('/')
                || path.len() > 70
                || path.chars().any(char::is_control)
                || path.split('/').any(|part| matches!(part, ".." | ".")))
        {
            return Err("invalid private terminal directory".into());
        }
        let configure = CancellationToken::new();
        #[cfg(windows)]
        {
            let distro = configuration
                .distribution
                .as_deref()
                .ok_or("WSL distribution required")?;
            let distributions = crate::terminal_wsl_win::list_distributions(&configure).await?;
            if !distributions.iter().any(|name| name == distro) {
                return Err(format!("WSL distribution '{distro}' not found").into());
            }
        }
        let backend = Arc::new(Self::new(configuration));
        let mut version = backend.command(if isolated { "/usr/bin/tmux" } else { "tmux" })?;
        version.arg("-V");
        let (ok, bytes, _) = Self::output(version, &configure).await?;
        if !ok || !bytes.starts_with(b"tmux ") {
            return Err("tmux unavailable in selected terminal environment".into());
        }
        if isolated {
            let mut initialize = backend.command("/bin/sh")?;
            // Constant program and positional arguments: configuration never
            // becomes shell syntax. Existing unmarked directories are refused.
            initialize.args(["-c", r#"set -eu
root=$1
owner=$2
if [ -e "$root" ]; then
  [ -d "$root" ] && [ ! -L "$root" ] && [ -f "$root/owner" ] && [ ! -L "$root/owner" ]
  [ "$(cat "$root/owner")" = "$owner" ]
else
  umask 077
  mkdir -- "$root"
  printf '%s' "$owner" > "$root/owner"
  printf '%s\n' 'set -g history-limit 1024' 'set -g set-clipboard off' 'set -g exit-empty on' > "$root/tmux.conf"
fi
test -x /bin/bash
"#, "miocube-terminal", &backend.configuration.directory, &owner]);
            if !Self::output(initialize, &configure).await?.0 {
                return Err("terminal directory ownership or shell prerequisite failed".into());
            }
        }
        Ok(backend)
    }

    // Only the same workspace must serialize startup, adoption and rollback.
    // Weak entries keep arbitrary requests for absent names from accumulating.
    fn workspace_gate(&self, workspace: &str) -> Arc<Mutex<()>> {
        let mut operations = self.operations.lock().unwrap();
        let gates = &mut operations.gates;
        if let Some(gate) = gates.get(workspace).and_then(Weak::upgrade) {
            return gate;
        }
        gates.retain(|_, gate| gate.strong_count() != 0);
        let gate = Arc::new(Mutex::new(()));
        gates.insert(workspace.to_owned(), Arc::downgrade(&gate));
        gate
    }

    fn release_slot(&self, workspace: &str) {
        let mut operations = self.operations.lock().unwrap();
        operations.provisional.remove(workspace);
    }

    pub async fn list(&self, cancel: &CancellationToken) -> Result<Vec<String>, ClientError> {
        let mut command = self.tmux()?;
        command.args(["list-sessions", "-F", "#{session_name}"]);
        let (ok, out, err) = Self::output(command, cancel).await?;
        if !ok {
            // A last-session exit removes the server, sometimes leaving its
            // socket inode. Other failures are not reported as an empty list.
            let error = String::from_utf8_lossy(&err);
            if error.starts_with("no server running")
                || (error.starts_with("error connecting to ")
                    && error.contains("No such file or directory"))
            {
                return Ok(Vec::new());
            }
            return Err(format!("tmux session list failed: {}", error.trim()).into());
        }
        let mut names = String::from_utf8_lossy(&out)
            .lines()
            .filter(|name| terminal::validate_workspace(name).is_ok())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        names.truncate(terminal::MAX_WORKSPACES);
        Ok(names)
    }

    pub async fn create(
        self: &Arc<Self>,
        requested: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<ProvisionalWorkspace, ClientError> {
        if let Some(workspace) = requested {
            return self.create_named(workspace, cancel).await;
        }
        if self.is_isolated() {
            let workspace = format!("mio-{}", hex::encode(rand::random::<[u8; 16]>()));
            return self.create_named(workspace, cancel).await;
        }
        self.create_unnamed_default(cancel).await
    }

    async fn create_named(
        self: &Arc<Self>,
        workspace: String,
        cancel: &CancellationToken,
    ) -> Result<ProvisionalWorkspace, ClientError> {
        terminal::validate_workspace(&workspace)?;
        let gate = self.workspace_gate(&workspace);
        let operation = gate.lock().await;
        // Reserve before listing. Each concurrent creator counts earlier
        // reservations, even if they finish while list-sessions is running.
        let (mut occupied, unnamed_in_flight) = {
            let mut operations = self.operations.lock().unwrap();
            if operations.provisional.len() + operations.unnamed_in_flight
                >= terminal::MAX_WORKSPACES
            {
                return Err("terminal workspace limit reached".into());
            }
            let earlier = operations.provisional.clone();
            let unnamed = operations.unnamed_in_flight;
            if !operations.provisional.insert(workspace.clone()) {
                return Err("terminal workspace already exists".into());
            }
            (earlier, unnamed)
        };
        let mut pending = ProvisionalWorkspace {
            backend: self.clone(),
            name: workspace.clone(),
            submitted: false,
            acknowledged: false,
        };
        occupied.extend(self.list(cancel).await?);
        if occupied.contains(&workspace) {
            return Err("terminal workspace already exists".into());
        }
        if occupied.len() + unnamed_in_flight >= terminal::MAX_WORKSPACES {
            return Err("terminal workspace limit reached".into());
        }
        let mut command = self.tmux()?;
        if self.is_isolated() {
            let directory = format!("{}/{}", self.configuration.directory, workspace);
            let mut mkdir = self.command("/bin/mkdir")?;
            mkdir.args(["-p", "-m", "700", "--", &directory]);
            if !Self::output(mkdir, cancel).await?.0 {
                return Err("terminal workspace directory creation failed".into());
            }
            command.args([
                "new-session",
                "-d",
                "-s",
                &workspace,
                "-c",
                &directory,
                "/bin/bash",
                "--noprofile",
                "--norc",
            ]);
        } else {
            command.args(["new-session", "-d", "-s", &workspace]);
        }
        if cancel.is_cancelled() {
            return Err("terminal operation cancelled".into());
        }
        pending.submitted = true;
        // Once submitted, observe the bounded command independently of the
        // request. Losing its stdout is not proof that no session was created.
        let result = Self::output(command, &CancellationToken::new()).await;
        drop(operation);
        match result {
            Ok((true, _, _)) => Ok(pending),
            Ok((false, _, ref err))
                if String::from_utf8_lossy(err).contains("duplicate session") =>
            {
                // Confirmed duplicate: do not kill an existing external session.
                pending.submitted = false;
                drop(pending);
                Err("terminal workspace already exists".into())
            }
            other => {
                pending.settle(false).await?;
                other?;
                Err("terminal workspace creation failed".into())
            }
        }
    }

    async fn create_unnamed_default(
        self: &Arc<Self>,
        cancel: &CancellationToken,
    ) -> Result<ProvisionalWorkspace, ClientError> {
        let _unnamed_lock = tokio::select! { biased;
            _ = cancel.cancelled() => return Err("terminal operation cancelled".into()),
            guard = self.unnamed_create.lock() => guard,
        };
        let (mut occupied, reservation) = {
            let mut operations = self.operations.lock().unwrap();
            if operations.provisional.len() + operations.unnamed_in_flight
                >= terminal::MAX_WORKSPACES
            {
                return Err("terminal workspace limit reached".into());
            }
            let earlier = operations.provisional.clone();
            operations.unnamed_in_flight += 1;
            (
                earlier,
                UnnamedReservation {
                    backend: self,
                    active: true,
                },
            )
        };
        occupied.extend(self.list(cancel).await?);
        if occupied.len() >= terminal::MAX_WORKSPACES {
            return Err("terminal workspace limit reached".into());
        }
        if cancel.is_cancelled() {
            return Err("terminal operation cancelled".into());
        }
        let mut command = self.tmux()?;
        command.args(["new-session", "-d", "-P", "-F", "#{session_name}"]);
        let (ok, out, err) = Self::output(command, &CancellationToken::new()).await?;
        if !ok {
            return Err(format!(
                "terminal workspace creation failed: {}",
                String::from_utf8_lossy(&err).trim()
            )
            .into());
        }
        let workspace = String::from_utf8(out)?.trim().to_owned();
        terminal::validate_workspace(&workspace)?;
        reservation.promote(&workspace);
        Ok(ProvisionalWorkspace {
            backend: self.clone(),
            name: workspace,
            submitted: true,
            acknowledged: false,
        })
    }

    async fn settle_creation(
        &self,
        workspace: &str,
        acknowledged: bool,
    ) -> Result<(), ClientError> {
        let gate = self.workspace_gate(workspace);
        let _operation = gate.lock().await;
        let provisional = self
            .operations
            .lock()
            .unwrap()
            .provisional
            .contains(workspace);
        if !provisional {
            // A successful attachment or explicit End already took ownership.
            return Ok(());
        }
        if !acknowledged {
            let cleanup = CancellationToken::new();
            let result = async {
                if self
                    .list(&cleanup)
                    .await?
                    .iter()
                    .any(|name| name == workspace)
                {
                    self.end_unlocked(workspace, &cleanup).await?;
                }
                Ok::<_, ClientError>(())
            }
            .await;
            if let Err(error) = result {
                self.cleanup_unknown.store(true, Ordering::Release);
                return Err(format!("unresolved provisional terminal {workspace}: {error}").into());
            }
        }
        self.release_slot(workspace);
        Ok(())
    }

    pub async fn end(
        &self,
        workspace: &str,
        cancel: &CancellationToken,
    ) -> Result<(), ClientError> {
        terminal::validate_workspace(workspace)?;
        let gate = self.workspace_gate(workspace);
        let _operation = gate.lock().await;
        self.end_unlocked(workspace, cancel).await?;
        self.release_slot(workspace);
        Ok(())
    }

    async fn end_unlocked(
        &self,
        workspace: &str,
        cancel: &CancellationToken,
    ) -> Result<(), ClientError> {
        let mut command = self.tmux()?;
        // kill-session acknowledges destruction of the exact target. After the
        // last session, exit-empty can shut down the server before a second command.
        command.args(["kill-session", "-t", &format!("={workspace}")]);
        if !Self::output(command, cancel).await?.0 {
            return Err("terminal workspace no longer exists or could not end".into());
        }
        Ok(())
    }
    pub async fn attach(
        self: &Arc<Self>,
        workspace: &str,
        columns: u16,
        rows: u16,
        cancel: &CancellationToken,
    ) -> Result<(ControlClient, Option<PendingAttachment>), ClientError> {
        terminal::validate_workspace(workspace)?;
        terminal::validate_size(columns, rows)?;
        let gate = self.workspace_gate(workspace);
        let operation = tokio::select! { biased;
            _ = cancel.cancelled() => return Err("terminal attachment cancelled".into()),
            lock = gate.lock_owned() => lock,
        };
        if !self
            .list(cancel)
            .await?
            .iter()
            .any(|name| name == workspace)
        {
            return Err("terminal workspace no longer exists".into());
        }
        if cancel.is_cancelled() {
            return Err("terminal attachment cancelled".into());
        }
        #[cfg(windows)]
        let mut child = {
            let mut command = self.command("/bin/sh")?;
            command.args([
                "-c",
                WSL_ATTACH,
                "miocube-terminal-attach",
                "-N", // The supervised process must never become a server.
            ]);
            if self.is_isolated() {
                command.args([
                    "-S",
                    &self.socket(),
                    "-f",
                    &format!("{}/tmux.conf", self.configuration.directory),
                ]);
            }
            command
                .arg("-C")
                .args(["attach-session", "-t", &format!("={workspace}")])
                .stdin_piped(true)
                .stderr_piped(false);
            command.spawn()?
        };
        #[cfg(not(windows))]
        let mut child = {
            let mut command = self.tmux()?;
            command
                .arg("-C")
                .args(["attach-session", "-t", &format!("={workspace}")])
                .stdin(Stdio::piped())
                .stderr(Stdio::null());
            command.spawn()?
        };
        let input = child.stdin.take().ok_or("terminal stdin unavailable")?;
        let output = child.stdout.take().ok_or("terminal stdout unavailable")?;
        let mut client = ControlClient {
            child,
            input: Some(input),
            output: Some(BufReader::new(output)),
            workspace: workspace.to_owned(),
            backend: Arc::downgrade(self),
            settled: false,
            #[cfg(windows)]
            guest: None,
        };
        self.live_clients.fetch_add(1, Ordering::AcqRel);
        let resize = TerminalInput::Resize { columns, rows };
        let ready = detach_budget(cancel, async {
            // Even when revoked during startup, read the identity so close
            // can settle the guest rather than just killing the WSL launcher.
            #[cfg(windows)]
            {
                let output = client
                    .output
                    .as_mut()
                    .ok_or("terminal stdout unavailable")?;
                client.guest = Some(GuestClient::read(output).await?);
            }
            let input = client.input.as_mut().ok_or("terminal stdin unavailable")?;
            tokio::select! { biased;
                _ = cancel.cancelled() => Err("terminal attachment cancelled".into()),
                result = ControlClient::write_input(input, workspace, &resize) => result,
            }
        })
        .await
        .unwrap_or_else(|error| Err(error.into()));
        if let Err(primary) = ready {
            let _ = client.close(cancel).await;
            return Err(primary);
        }
        let provisional = self
            .operations
            .lock()
            .unwrap()
            .provisional
            .contains(workspace);
        let handoff = provisional.then(|| PendingAttachment {
            backend: self.clone(),
            workspace: workspace.to_owned(),
            _operation: operation,
        });
        Ok((client, handoff))
    }
}

#[cfg(all(test, target_os = "linux", feature = "nat-lab-test-hooks"))]
#[tokio::test]
async fn provisional_workspace_is_adopted_at_ready_not_at_resize() -> Result<(), ClientError> {
    let root = tempfile::tempdir()?;
    let backend = Tmux::configure(
        TerminalProvider {
            directory: root.path().join("tmux").to_str().unwrap().to_owned(),
            distribution: None,
        },
        "test".into(),
    )
    .await?;
    let cancel = CancellationToken::new();
    for (ready, acknowledged) in [(false, false), (true, false), (false, true)] {
        let created = backend.create(None, &cancel).await?;
        let name = created.name().to_owned();
        let (client, handoff) = backend.attach(&name, 80, 24, &cancel).await?;
        let handoff = handoff.expect("initial resize must not settle Create");
        assert!(backend.workspace_gate(&name).try_lock().is_err());
        assert!(
            backend
                .operations
                .lock()
                .unwrap()
                .provisional
                .contains(&name)
        );
        if ready {
            handoff.ready();
            client.close(&cancel).await?;
        } else {
            let revoked = CancellationToken::new();
            revoked.cancel();
            client.close(&revoked).await?;
            drop(handoff);
        }
        created.settle(acknowledged).await?;
        assert_eq!(backend.live_clients.load(Ordering::Acquire), 0);
        assert_eq!(
            backend.list(&cancel).await?.contains(&name),
            ready || acknowledged
        );
        if ready || acknowledged {
            let (reopened, handoff) = backend.attach(&name, 80, 24, &cancel).await?;
            assert!(handoff.is_none());
            reopened.close(&cancel).await?;
            backend.end(&name, &cancel).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn short_command_records_reach_the_pane_before_stdin_eof() {
    let workspace = format!("mio-{}", "a".repeat(32));
    // LocalAPI sends each padded base64 line as soon as stdin produces it.
    for (line, keys) in [
        (b"AA==\n".as_slice(), "41 41 3d 3d 0a"),
        (b"/wo=\n".as_slice(), "2f 77 6f 3d 0a"),
        (b".\n".as_slice(), "2e 0a"),
    ] {
        let input = TerminalInput::Bytes {
            data: line.to_vec(),
        };
        assert_eq!(
            ControlClient::encode(&workspace, &input).unwrap(),
            format!("send-keys -t ={workspace}: -H {keys}\n").into_bytes()
        );
    }
    assert_eq!(
        ControlClient::encode(
            "api",
            &TerminalInput::Resize {
                columns: 120,
                rows: 40,
            }
        )
        .unwrap(),
        b"resize-window -t =api: -x 120 -y 40\n".to_vec()
    );
}

pub(crate) struct ControlClient {
    child: ProcessChild,
    pub input: Option<ControlInput>,
    pub output: Option<BufReader<ControlOutput>>,
    workspace: String,
    backend: Weak<Tmux>,
    settled: bool,
    #[cfg(windows)]
    guest: Option<GuestClient>,
}
impl ControlClient {
    fn settled(&mut self) {
        if !self.settled {
            self.settled = true;
            if let Some(backend) = self.backend.upgrade() {
                backend.live_clients.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }
    fn encode(workspace: &str, input: &TerminalInput) -> Result<Vec<u8>, ClientError> {
        input.validate()?;
        match input {
            TerminalInput::Bytes { data } => {
                crate::native_terminal::encode_tmux_bytes(workspace, data, INPUT_COMMAND_BYTES)
            }
            TerminalInput::Resize { columns, rows } => {
                Ok(format!("resize-window -t ={workspace}: -x {columns} -y {rows}\n").into_bytes())
            }
            TerminalInput::Detach => Ok(b"detach-client\n".to_vec()),
        }
    }
    pub async fn write_input(
        pipe: &mut ControlInput,
        workspace: &str,
        input: &TerminalInput,
    ) -> Result<(), ClientError> {
        let bytes = Self::encode(workspace, input)?;
        tokio::time::timeout(COMMAND_BUDGET, pipe.write_all(&bytes)).await??;
        Ok(())
    }
    pub async fn close(mut self, cancel: &CancellationToken) -> Result<(), ClientError> {
        // The budget includes writing detach, even when the PTY/control pipe
        // is under legitimate backpressure. Kill only this own client, never
        // its retained tmux session/server.
        let input = self.input.take();
        let output = self.output.take();
        let protocol = detach_budget(cancel, async {
            let detaching = async {
                if let Some(mut input) = input {
                    if let Err(error) = input.write_all(b"detach-client\n").await {
                        if error.kind() != std::io::ErrorKind::BrokenPipe {
                            return Err(error);
                        }
                    }
                }
                Ok::<_, std::io::Error>(())
            };
            let draining = async {
                if let Some(output) = output {
                    let copied = tokio::io::copy(
                        &mut output.take(MAX_CLOSE_DRAIN + 1),
                        &mut tokio::io::sink(),
                    )
                    .await?;
                    if copied > MAX_CLOSE_DRAIN {
                        return Err(std::io::Error::other(
                            "terminal detach drain exceeded bound",
                        ));
                    }
                }
                Ok::<_, std::io::Error>(())
            };
            // tmux's control client must flush its final stdout before it
            // exits. Dropping that pipe before wait can strand normal detach.
            // Drain concurrently with input and wait, also under backpressure.
            let (_, _, status) = tokio::try_join!(detaching, draining, self.child.wait())?;
            Ok::<_, std::io::Error>(status)
        })
        .await;
        match protocol {
            Ok(Ok(status)) if status.success() && self.has_client_identity() => {
                self.settled();
                Ok(())
            }
            _ => {
                tokio::time::timeout(KILL_BUDGET, self.kill_and_wait()).await??;
                self.settled();
                Err("terminal attachment process failed or detach exceeded deadline".into())
            }
        }
    }
    fn has_client_identity(&self) -> bool {
        #[cfg(windows)]
        return self.guest.is_some();
        #[cfg(not(windows))]
        true
    }

    async fn kill_and_wait(&mut self) -> Result<(), ClientError> {
        #[cfg(windows)]
        {
            let backend = self.backend.upgrade().ok_or("terminal provider ended")?;
            let guest = self
                .guest
                .as_ref()
                .ok_or("WSL terminal guest identity unproven")?;
            guest.settle(&backend).await?;
            self.settled();
        }
        // On WSL this reaps only the launcher, after confirming guest exit.
        let _ = self.child.start_kill();
        self.child.wait().await?;
        Ok(())
    }
    pub fn workspace(&self) -> &str {
        &self.workspace
    }
}

impl Drop for ControlClient {
    fn drop(&mut self) {
        if !self.settled {
            #[cfg(not(windows))]
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                self.settled();
                return;
            }
            if let Some(backend) = self.backend.upgrade() {
                // Keep unresolved attachment owners charged.
                backend.cleanup_unknown.store(true, Ordering::Release);
            }
        }
    }
}

pub(crate) async fn read_output(
    reader: &mut BufReader<ControlOutput>,
) -> Result<Option<Vec<u8>>, ClientError> {
    loop {
        let mut line = Vec::new();
        let count = reader
            .take(MAX_CONTROL_LINE as u64 + 1)
            .read_until(b'\n', &mut line)
            .await?;
        if count == 0 {
            return Ok(None);
        }
        if line.len() > MAX_CONTROL_LINE || line.last() != Some(&b'\n') {
            return Err("terminal control line too large or truncated".into());
        }
        if line.starts_with(b"%exit") {
            return Ok(None);
        }
        if line.starts_with(b"%error") {
            return Err("terminal control operation failed".into());
        }
        let Some(output) = line.strip_prefix(b"%output ") else {
            continue;
        };
        let Some(offset) = output.iter().position(|byte| *byte == b' ') else {
            return Err("invalid tmux output record".into());
        };
        let encoded = &output[offset + 1..output.len() - 1];
        let mut bytes = Vec::with_capacity(encoded.len());
        let mut index = 0;
        while index < encoded.len() {
            if encoded[index] == b'\\' {
                let digits = encoded
                    .get(index + 1..index + 4)
                    .ok_or("truncated tmux output escape")?;
                if !digits.iter().all(|byte| matches!(byte, b'0'..=b'7')) {
                    return Err("invalid tmux output escape".into());
                }
                let number = ((digits[0] - b'0') as u16) * 64
                    + ((digits[1] - b'0') as u16) * 8
                    + (digits[2] - b'0') as u16;
                if number > 255 {
                    return Err("invalid tmux output byte".into());
                }
                bytes.push(number as u8);
                index += 4;
            } else {
                bytes.push(encoded[index]);
                index += 1;
            }
        }
        return Ok(Some(bytes));
    }
}

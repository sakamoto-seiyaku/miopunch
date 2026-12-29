//! Windows WSL execution adapter supporting both interactive user processes
//! and Session-0 `LocalSystem` service execution under the active logged-in
//! Windows user's primary token and environment block.

use crate::native_client::ClientError;
use std::{
    ffi::c_void,
    io,
    os::windows::io::{FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio_util::sync::CancellationToken;
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation,
            WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Security::{
            DuplicateTokenEx, SECURITY_ATTRIBUTES, SecurityImpersonation, TOKEN_ACCESS_MASK,
            TokenPrimary,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
            FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        },
        System::{
            Pipes::CreatePipe,
            RemoteDesktop::{
                ProcessIdToSessionId, WTS_CURRENT_SERVER_HANDLE, WTS_SESSION_INFOW, WTSActive,
                WTSEnumerateSessionsW, WTSFreeMemory, WTSGetActiveConsoleSessionId,
                WTSQueryUserToken,
            },
            SystemServices::MAXIMUM_ALLOWED,
            Threading::{
                CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
                GetExitCodeProcess, INFINITE, PROCESS_INFORMATION, STARTF_USESTDHANDLES,
                STARTUPINFOW, TerminateProcess, WaitForSingleObject,
            },
        },
    },
    core::{PCWSTR, PWSTR, w},
};
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};

const NO_ACTIVE_USER_SESSION_ERROR: &str =
    "当前无已登录 Windows 用户会话，无法访问用户 WSL (no active logged-in Windows user session)";
const MAX_WSL_DISTROS: usize = 32;
const MAX_WSL_DISTRO_NAME_LEN: usize = 128;
const DISCOVERY_OUTPUT_LIMIT: usize = 128 * 1024;
const DISCOVERY_BUDGET: Duration = Duration::from_secs(5);

// Serialize inheritable child pipe creation with CreateProcessAsUserW so two
// concurrent spawns never inherit each other's pipe handles.
static SPAWN_LOCK: Mutex<()> = Mutex::new(());

struct HandleGuard(HANDLE);

// SAFETY: Win32 kernel handles (process, thread, token, pipe) are safe to
// transfer across threads and close once on drop.
unsafe impl Send for HandleGuard {}
unsafe impl Sync for HandleGuard {}

impl HandleGuard {
    fn into_raw(mut self) -> *mut c_void {
        let raw = self.0.0;
        self.0 = HANDLE::default();
        raw
    }
}

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an owned valid Win32 handle.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct EnvBlockGuard(*mut c_void);

impl Drop for EnvBlockGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `CreateEnvironmentBlock`.
            unsafe {
                let _ = DestroyEnvironmentBlock(self.0 as *const c_void);
            }
        }
    }
}

struct WtsMemGuard(*mut c_void);

impl Drop for WtsMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `WTSEnumerateSessionsW`.
            unsafe {
                WTSFreeMemory(self.0);
            }
        }
    }
}

fn encode_wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

fn wsl_executable_and_root() -> Result<(PathBuf, PathBuf), ClientError> {
    let system_root =
        std::env::var_os("SystemRoot").ok_or("Windows system directory unavailable")?;
    let root = PathBuf::from(system_root);
    let exe = root.join("System32").join("wsl.exe");
    Ok((exe, root))
}

fn is_session_zero() -> bool {
    let mut session_id = 0u32;
    // SAFETY: Queries the current process's WTS session ID.
    unsafe { ProcessIdToSessionId(std::process::id(), &mut session_id).is_ok() && session_id == 0 }
}

fn acquire_active_user_token() -> Result<HandleGuard, ClientError> {
    // 1. Prefer the active interactive console session.
    // SAFETY: `WTSGetActiveConsoleSessionId` takes no arguments and is always safe.
    let console_sid = unsafe { WTSGetActiveConsoleSessionId() };
    if console_sid != 0 && console_sid != u32::MAX {
        let mut raw_token = HANDLE::default();
        // SAFETY: `WTSQueryUserToken` writes an owned token handle on success.
        if unsafe { WTSQueryUserToken(console_sid, &mut raw_token).is_ok() }
            && !raw_token.is_invalid()
        {
            return Ok(HandleGuard(raw_token));
        }
    }

    // 2. Fallback: enumerate sessions and pick the first WTSActive non-Session-0 user session.
    let mut sessions_ptr: *mut WTS_SESSION_INFOW = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: `WTSEnumerateSessionsW` allocates `sessions_ptr` freed by `WtsMemGuard`.
    if unsafe {
        WTSEnumerateSessionsW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            0,
            1,
            &mut sessions_ptr,
            &mut count,
        )
        .is_ok()
    } && !sessions_ptr.is_null()
    {
        let _mem = WtsMemGuard(sessions_ptr.cast::<c_void>());
        // SAFETY: `sessions_ptr` points to `count` valid `WTS_SESSION_INFOW` entries.
        let sessions = unsafe { std::slice::from_raw_parts(sessions_ptr, count as usize) };
        for session in sessions {
            if session.SessionId == 0 || session.State != WTSActive {
                continue;
            }
            let mut raw_token = HANDLE::default();
            // SAFETY: `WTSQueryUserToken` writes an owned token handle on success.
            if unsafe { WTSQueryUserToken(session.SessionId, &mut raw_token).is_ok() }
                && !raw_token.is_invalid()
            {
                return Ok(HandleGuard(raw_token));
            }
        }
    }

    Err(NO_ACTIVE_USER_SESSION_ERROR.into())
}

/// Returns whether a logged-in Windows user session is available for WSL execution.
///
/// Outside Session 0 (standalone / interactive user process) this is always `true`.
/// Inside Session 0 (`LocalSystem` service) it checks whether an active user token
/// can be acquired from the console or an active WTS session.
pub(crate) fn has_active_user_session() -> bool {
    if !is_session_zero() {
        return true;
    }
    acquire_active_user_token().is_ok()
}

/// Formats a Win32 command line following Microsoft CRT (`CommandLineToArgvW`) rules.
fn format_windows_cmdline(program: &Path, args: &[String]) -> String {
    let mut out = String::new();
    push_windows_arg(&mut out, &program.to_string_lossy());
    for arg in args {
        out.push(' ');
        push_windows_arg(&mut out, arg);
    }
    out
}

fn push_windows_arg(out: &mut String, arg: &str) {
    let needs_quotes = arg.is_empty()
        || arg
            .chars()
            .any(|ch| matches!(ch, ' ' | '\t' | '\n' | '\x0b' | '"'));
    if !needs_quotes {
        out.push_str(arg);
        return;
    }
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            out.push(ch);
            backslashes = 0;
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
}

#[derive(Clone, Copy)]
enum PipeDirection {
    ParentWrite,
    ParentRead,
}

fn create_inheritable_pipe(
    direction: PipeDirection,
) -> Result<(HandleGuard, HandleGuard), ClientError> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: true.into(),
    };
    let mut read_raw = HANDLE::default();
    let mut write_raw = HANDLE::default();
    // SAFETY: `sa` is valid for the duration of `CreatePipe`; both returned handles are owned.
    unsafe { CreatePipe(&mut read_raw, &mut write_raw, Some(&sa), 0) }
        .map_err(|err| format!("CreatePipe failed: {err}"))?;
    let read_guard = HandleGuard(read_raw);
    let write_guard = HandleGuard(write_raw);

    let (parent, child) = match direction {
        PipeDirection::ParentWrite => (write_guard, read_guard),
        PipeDirection::ParentRead => (read_guard, write_guard),
    };
    // Clear inherit flag on the parent end so only the child end crosses CreateProcessAsUserW.
    // SAFETY: `parent.0` is an owned valid pipe handle.
    unsafe { SetHandleInformation(parent.0, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) }
        .map_err(|err| format!("SetHandleInformation failed: {err}"))?;
    Ok((parent, child))
}

fn open_inheritable_nul(for_read: bool) -> Result<HandleGuard, ClientError> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: true.into(),
    };
    let access = if for_read {
        FILE_GENERIC_READ.0
    } else {
        FILE_GENERIC_WRITE.0
    };
    // SAFETY: Opens the built-in NUL device with an inheritable handle.
    let raw = unsafe {
        CreateFileW(
            w!("NUL"),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            Some(&sa),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .map_err(|err| format!("CreateFileW(NUL) failed: {err}"))?;
    Ok(HandleGuard(raw))
}

fn into_tokio_file(handle: HandleGuard) -> tokio::fs::File {
    let raw = handle.into_raw();
    // SAFETY: `raw` is a uniquely owned Win32 pipe handle transferred to `OwnedHandle`.
    let owned = unsafe { OwnedHandle::from_raw_handle(raw) };
    tokio::fs::File::from_std(std::fs::File::from(owned))
}

pub(crate) struct WslCommand {
    args: Vec<String>,
    stdin_piped: bool,
    stdout_piped: bool,
    stderr_piped: bool,
}

impl WslCommand {
    pub(crate) fn new() -> Self {
        Self {
            args: Vec::new(),
            stdin_piped: false,
            stdout_piped: true,
            stderr_piped: true,
        }
    }

    pub(crate) fn arg(&mut self, arg: impl Into<String>) -> &mut Self {
        self.args.push(arg.into());
        self
    }

    pub(crate) fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub(crate) fn stdin_piped(&mut self, piped: bool) -> &mut Self {
        self.stdin_piped = piped;
        self
    }

    pub(crate) fn stderr_piped(&mut self, piped: bool) -> &mut Self {
        self.stderr_piped = piped;
        self
    }

    pub(crate) fn spawn(&self) -> Result<WslChild, ClientError> {
        let (wsl_exe, system_root) = wsl_executable_and_root()?;
        if !is_session_zero() {
            return self.spawn_user(&wsl_exe);
        }
        self.spawn_as_active_user(&wsl_exe, &system_root)
    }

    fn spawn_user(&self, wsl_exe: &Path) -> Result<WslChild, ClientError> {
        let mut command = tokio::process::Command::new(wsl_exe);
        command
            .args(&self.args)
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdin(if self.stdin_piped {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(if self.stdout_piped {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(if self.stderr_piped {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        let stdin = child.stdin.take().map(WslStdin::User);
        let stdout = child.stdout.take().map(WslStdout::User);
        let stderr = child.stderr.take().map(WslStderr::User);
        Ok(WslChild {
            stdin,
            stdout,
            stderr,
            inner: WslChildInner::User(child),
        })
    }

    fn spawn_as_active_user(
        &self,
        wsl_exe: &Path,
        system_root: &Path,
    ) -> Result<WslChild, ClientError> {
        let user_token = acquire_active_user_token()?;

        let mut primary_raw = HANDLE::default();
        // SAFETY: Duplicates the logged-in user's token into a primary token for CreateProcessAsUserW.
        unsafe {
            DuplicateTokenEx(
                user_token.0,
                TOKEN_ACCESS_MASK(MAXIMUM_ALLOWED),
                None,
                SecurityImpersonation,
                TokenPrimary,
                &mut primary_raw,
            )
        }
        .map_err(|err| format!("DuplicateTokenEx(TokenPrimary) failed: {err}"))?;
        let primary_token = HandleGuard(primary_raw);

        let mut env_ptr: *mut c_void = std::ptr::null_mut();
        // SAFETY: Creates the target user's clean environment block (without inheriting LocalSystem env).
        if unsafe { CreateEnvironmentBlock(&mut env_ptr, primary_token.0.0, 0) } == 0
            || env_ptr.is_null()
        {
            return Err(format!(
                "CreateEnvironmentBlock failed: {}",
                io::Error::last_os_error()
            )
            .into());
        }
        let env_block = EnvBlockGuard(env_ptr);

        let exe_wide = encode_wide(&wsl_exe.to_string_lossy());
        let mut cmdline_wide = encode_wide(&format_windows_cmdline(wsl_exe, &self.args));
        let cwd_wide = encode_wide(&system_root.to_string_lossy());
        let mut desktop_wide = encode_wide(r"winsta0\default");

        let (parent_stdin, parent_stdout, parent_stderr, process_guard) = {
            let _spawn_guard = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());

            let (parent_stdin, child_stdin) = if self.stdin_piped {
                let (p, c) = create_inheritable_pipe(PipeDirection::ParentWrite)?;
                (Some(p), c)
            } else {
                (None, open_inheritable_nul(true)?)
            };
            let (parent_stdout, child_stdout) = if self.stdout_piped {
                let (p, c) = create_inheritable_pipe(PipeDirection::ParentRead)?;
                (Some(p), c)
            } else {
                (None, open_inheritable_nul(false)?)
            };
            let (parent_stderr, child_stderr) = if self.stderr_piped {
                let (p, c) = create_inheritable_pipe(PipeDirection::ParentRead)?;
                (Some(p), c)
            } else {
                (None, open_inheritable_nul(false)?)
            };

            let startup = STARTUPINFOW {
                cb: size_of::<STARTUPINFOW>() as u32,
                lpDesktop: PWSTR(desktop_wide.as_mut_ptr()),
                dwFlags: STARTF_USESTDHANDLES,
                hStdInput: child_stdin.0,
                hStdOutput: child_stdout.0,
                hStdError: child_stderr.0,
                ..Default::default()
            };
            let mut process_info = PROCESS_INFORMATION::default();
            let creation_flags = CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT;

            // SAFETY: `primary_token` is a valid primary token; `exe_wide`, `cmdline_wide`,
            // `cwd_wide`, `desktop_wide`, `env_block`, and child stdio handles all stay live until return.
            unsafe {
                CreateProcessAsUserW(
                    Some(primary_token.0),
                    PCWSTR(exe_wide.as_ptr()),
                    Some(PWSTR(cmdline_wide.as_mut_ptr())),
                    None,
                    None,
                    true,
                    creation_flags,
                    Some(env_block.0 as *const c_void),
                    PCWSTR(cwd_wide.as_ptr()),
                    &startup,
                    &mut process_info,
                )
            }
            .map_err(|err| format!("CreateProcessAsUserW(wsl.exe) failed: {err}"))?;

            // Drop the child ends immediately while still holding SPAWN_LOCK.
            drop(child_stdin);
            drop(child_stdout);
            drop(child_stderr);
            drop(HandleGuard(process_info.hThread));

            (
                parent_stdin,
                parent_stdout,
                parent_stderr,
                Arc::new(HandleGuard(process_info.hProcess)),
            )
        };

        Ok(WslChild {
            stdin: parent_stdin.map(into_tokio_file).map(WslStdin::Service),
            stdout: parent_stdout.map(into_tokio_file).map(WslStdout::Service),
            stderr: parent_stderr.map(into_tokio_file).map(WslStderr::Service),
            inner: WslChildInner::Service(ServiceChild {
                process: process_guard,
                exit_code: None,
                waiter: None,
            }),
        })
    }
}

pub(crate) enum WslStdin {
    User(tokio::process::ChildStdin),
    Service(tokio::fs::File),
}

impl AsyncWrite for WslStdin {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::User(inner) => Pin::new(inner).poll_write(cx, buf),
            Self::Service(inner) => Pin::new(inner).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::User(inner) => Pin::new(inner).poll_flush(cx),
            Self::Service(inner) => Pin::new(inner).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::User(inner) => Pin::new(inner).poll_shutdown(cx),
            Self::Service(inner) => Pin::new(inner).poll_shutdown(cx),
        }
    }
}

pub(crate) enum WslStdout {
    User(tokio::process::ChildStdout),
    Service(tokio::fs::File),
}

impl AsyncRead for WslStdout {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::User(inner) => Pin::new(inner).poll_read(cx, buf),
            Self::Service(inner) => Pin::new(inner).poll_read(cx, buf),
        }
    }
}

pub(crate) enum WslStderr {
    User(tokio::process::ChildStderr),
    Service(tokio::fs::File),
}

impl AsyncRead for WslStderr {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::User(inner) => Pin::new(inner).poll_read(cx, buf),
            Self::Service(inner) => Pin::new(inner).poll_read(cx, buf),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct WslExitStatus(bool);

impl WslExitStatus {
    pub(crate) fn success(self) -> bool {
        self.0
    }
}

struct ServiceChild {
    process: Arc<HandleGuard>,
    exit_code: Option<u32>,
    waiter: Option<tokio::task::JoinHandle<io::Result<u32>>>,
}

impl ServiceChild {
    fn try_wait(&mut self) -> io::Result<Option<WslExitStatus>> {
        if let Some(code) = self.exit_code {
            return Ok(Some(WslExitStatus(code == 0)));
        }
        // SAFETY: `self.process.0` is an owned valid process handle.
        let wait = unsafe { WaitForSingleObject(self.process.0, 0) };
        if wait == WAIT_OBJECT_0 {
            let mut code = 0u32;
            // SAFETY: `self.process.0` has already signaled exit.
            unsafe { GetExitCodeProcess(self.process.0, &mut code) }
                .map_err(|err| io::Error::other(err.to_string()))?;
            self.exit_code = Some(code);
            self.waiter = None;
            Ok(Some(WslExitStatus(code == 0)))
        } else if wait == WAIT_TIMEOUT {
            Ok(None)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn start_kill(&mut self) -> io::Result<()> {
        if self.exit_code.is_some() {
            return Ok(());
        }
        // SAFETY: `self.process.0` is the original process handle owned by this child.
        if let Err(err) = unsafe { TerminateProcess(self.process.0, 1) } {
            if self.try_wait()?.is_some() {
                return Ok(());
            }
            return Err(io::Error::other(err.to_string()));
        }
        Ok(())
    }

    async fn wait(&mut self) -> io::Result<WslExitStatus> {
        if let Some(status) = self.try_wait()? {
            return Ok(status);
        }
        if self.waiter.is_none() {
            let process = Arc::clone(&self.process);
            self.waiter = Some(tokio::task::spawn_blocking(move || {
                // SAFETY: `process.0` stays alive via `Arc<HandleGuard>` for the entire wait.
                let wait = unsafe { WaitForSingleObject(process.0, INFINITE) };
                if wait != WAIT_OBJECT_0 {
                    return Err(io::Error::last_os_error());
                }
                let mut code = 0u32;
                // SAFETY: `process.0` has signaled exit.
                unsafe { GetExitCodeProcess(process.0, &mut code) }
                    .map_err(|err| io::Error::other(err.to_string()))?;
                Ok(code)
            }));
        }
        let waiter = self.waiter.as_mut().expect("waiter initialized");
        let code = waiter
            .await
            .map_err(|err| io::Error::other(format!("WSL wait task failed: {err}")))??;
        self.waiter = None;
        self.exit_code = Some(code);
        Ok(WslExitStatus(code == 0))
    }
}

impl Drop for ServiceChild {
    fn drop(&mut self) {
        if self.exit_code.is_none() {
            // SAFETY: Terminate any live child process on drop (mirrors kill_on_drop).
            unsafe {
                let _ = TerminateProcess(self.process.0, 1);
            }
        }
    }
}

enum WslChildInner {
    User(tokio::process::Child),
    Service(ServiceChild),
}

pub(crate) struct WslChild {
    pub(crate) stdin: Option<WslStdin>,
    pub(crate) stdout: Option<WslStdout>,
    pub(crate) stderr: Option<WslStderr>,
    inner: WslChildInner,
}

impl WslChild {
    pub(crate) async fn wait(&mut self) -> io::Result<WslExitStatus> {
        match &mut self.inner {
            WslChildInner::User(child) => Ok(WslExitStatus(child.wait().await?.success())),
            WslChildInner::Service(child) => child.wait().await,
        }
    }

    pub(crate) fn start_kill(&mut self) -> io::Result<()> {
        match &mut self.inner {
            WslChildInner::User(child) => child.start_kill(),
            WslChildInner::Service(child) => child.start_kill(),
        }
    }
}

/// Runs a bounded `wsl.exe` command and captures its exit success, stdout, and stderr.
pub(crate) async fn output(
    command: WslCommand,
    cancel: &CancellationToken,
    max_bytes: usize,
    budget: Duration,
) -> Result<(bool, Vec<u8>, Vec<u8>), ClientError> {
    if cancel.is_cancelled() {
        return Err("terminal operation cancelled".into());
    }
    let mut child = command.spawn()?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or("WSL stdout missing")?
        .take(max_bytes as u64 + 1);
    let mut stderr = child
        .stderr
        .take()
        .ok_or("WSL stderr missing")?
        .take(max_bytes as u64 + 1);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let result = tokio::time::timeout(budget, async {
        tokio::select! { biased;
            _ = cancel.cancelled() => Err(io::Error::other("terminal operation cancelled")),
            result = async {
                let (status, _, _) = tokio::try_join!(
                    child.wait(),
                    stdout.read_to_end(&mut out),
                    stderr.read_to_end(&mut err)
                )?;
                Ok::<_, io::Error>(status)
            } => result,
        }
    })
    .await;
    match result {
        Ok(Ok(status)) if out.len() <= max_bytes && err.len() <= max_bytes => {
            Ok((status.success(), out, err))
        }
        _ => {
            let _ = child.start_kill();
            let joined = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
            if !matches!(joined, Ok(Ok(_))) {
                return Err("WSL command owner did not settle".into());
            }
            Err("WSL command failed or exceeded bounded output/deadline".into())
        }
    }
}

fn decode_wsl_text(bytes: &[u8]) -> Result<String, ClientError> {
    if bytes.starts_with(&[0xff, 0xfe]) || bytes.contains(&0) {
        if bytes.len() % 2 != 0 {
            return Err("invalid WSL environment output".into());
        }
        let words = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect::<Vec<_>>();
        Ok(String::from_utf16(&words)?)
    } else {
        Ok(String::from_utf8(bytes.to_vec())?)
    }
}

fn parse_wsl_list_output(bytes: &[u8]) -> Result<Vec<String>, ClientError> {
    let text = decode_wsl_text(bytes)?;
    let mut names = text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if names.len() > MAX_WSL_DISTROS
        || names
            .iter()
            .any(|name| name.len() > MAX_WSL_DISTRO_NAME_LEN || name.chars().any(char::is_control))
    {
        return Err("WSL environment list exceeded bounds".into());
    }
    names.sort();
    names.dedup();
    Ok(names)
}

/// Lists installed WSL distributions for the active Windows user (`wsl.exe -l -q`).
pub(crate) async fn list_distributions(
    cancel: &CancellationToken,
) -> Result<Vec<String>, ClientError> {
    let mut command = WslCommand::new();
    command.args(["-l", "-q"]);
    let (ok, bytes, err) = output(command, cancel, DISCOVERY_OUTPUT_LIMIT, DISCOVERY_BUDGET).await?;
    if !ok {
        let detail = decode_wsl_text(&err)
            .ok()
            .map(|text| text.trim_start_matches('\u{feff}').trim().to_owned())
            .filter(|text| !text.is_empty());
        return match detail {
            Some(detail) => Err(format!(
                "WSL environment discovery failed; no installation attempted: {detail}"
            )
            .into()),
            None => Err("WSL environment discovery failed; no installation attempted".into()),
        };
    }
    parse_wsl_list_output(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_wsl_list_handles_utf16le_bom_and_utf8() {
        let utf16: Vec<u8> = "\u{feff}Ubuntu-24.04\r\nDebian\r\nUbuntu-24.04\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(
            parse_wsl_list_output(&utf16).unwrap(),
            vec!["Debian".to_owned(), "Ubuntu-24.04".to_owned()]
        );
        assert_eq!(
            parse_wsl_list_output(b"Ubuntu\n\nAlpine\n").unwrap(),
            vec!["Alpine".to_owned(), "Ubuntu".to_owned()]
        );
    }

    #[test]
    fn format_windows_cmdline_quotes_spaces_empty_and_backslashes() {
        let line = format_windows_cmdline(
            Path::new(r"C:\Windows\System32\wsl.exe"),
            &[
                "--distribution".into(),
                "Ubuntu 24.04".into(),
                "--".into(),
                "tmux".into(),
                "list-sessions".into(),
                "-F".into(),
                "#{session_name}".into(),
                "".into(),
                r#"a\"b"#.into(),
            ],
        );
        assert_eq!(
            line,
            r#"C:\Windows\System32\wsl.exe --distribution "Ubuntu 24.04" -- tmux list-sessions -F #{session_name} "" "a\\\"b""#
        );
    }
}

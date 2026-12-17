//! One-shot UAC elevation relay for Admin-tier Windows Service Conn #1 requests.
//!
//! Keeps the interactive desktop companion running unelevated (preserving
//! Explorer drag-drop / UIPI and principle of least privilege) while allowing
//! Admin actions such as creating/joining a network, exporting/acknowledging
//! recovery cards, approving subnet routes, or managing device confirmations
//! to elevate via a single UAC prompt.
//!
//! Security invariants:
//! - Zero secrets ever appear on command lines or touch disk.
//! - The parent creates a single-instance duplex Named Pipe
//!   (`FILE_FLAG_FIRST_PIPE_INSTANCE | PIPE_REJECT_REMOTE_CLIENTS`) with an
//!   explicit non-inheritable minimal client-access DACL (`0x0012019b`,
//!   excluding `FILE_CREATE_PIPE_INSTANCE` and `WRITE_DAC`) permitting only
//!   the current user SID and `BUILTIN\Administrators`.
//! - If a same-user process connects prematurely before the elevated helper,
//!   the parent disconnects the rogue client and keeps the single-instance
//!   server handle open rather than dropping it (preventing pipe-squatting).
//! - The parent retains an `Arc` handle to the spawned helper process until
//!   `GetNamedPipeClientProcessId == child_pid` succeeds (preventing PID
//!   recycling).
//! - The elevated helper connects with `SECURITY_SQOS_PRESENT |
//!   SECURITY_IDENTIFICATION`, verifies `TokenElevation`, and verifies that
//!   `GetNamedPipeServerProcessId` matches the expected parent PID, creation
//!   timestamp, and executable image path before reading any request.
//! - The helper connects to the service via `PipeRole::UserElevatedControl`
//!   (never evicting the companion's `UserCompanion` lease), dispatches at most
//!   one allowlisted request (streaming `EncryptedBackup` archives when needed),
//!   returns the response, and exits.

use std::time::Duration;

use miocube_types::host_ipc::{
    LocalApiAccessTier, LocalApiErrorCode, UserControlRequest, UserControlResponse,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use super::{
    config::validate_service_name,
    ipc::{FrameKind, FrameReader, MAX_FRAME_BYTES, WRITE_TIMEOUT, write_json_frame_with_timeout},
    user_protocol::{SessionReply, SessionRequest, required_control_tier},
};
use crate::local_api::archive;

pub const ELEVATED_PIPE_PREFIX: &str = r"\\.\pipe\MioCube.ElevatedAction.";
const ELEVATED_TOKEN_HEX_LEN: usize = 32;
pub const ELEVATED_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
pub const ELEVATED_RPC_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug, Error)]
pub enum ElevatedControlError {
    #[error("已取消管理员授权，本次操作未执行。")]
    Cancelled,
    #[error("{message}")]
    Rejected {
        code: Option<String>,
        message: String,
    },
    #[error("{0}")]
    Failed(String),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ElevatedControlPayload {
    Standard { request: UserControlRequest },
    Session { session: SessionRequest },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ElevatedControlReply {
    Standard {
        response: UserControlResponse,
    },
    Session {
        reply: SessionReply,
    },
    SessionRejected {
        #[serde(default)]
        code: Option<String>,
        message: String,
    },
    ArchiveReady {
        length: u64,
    },
    Error {
        message: String,
    },
}

/// Returns `true` when `request` is eligible for one-shot UAC elevation.
///
/// Only request-response operations that require `Admin` (or conditionally
/// require `Admin` on remote providers, i.e. `SetVirtualIpRule` and
/// `SetSubnetRule`) are permitted. Long-lived streaming commands such as
/// `StartLinkThroughput` are excluded because their events belong to the
/// persistent Conn #1 session.
pub fn is_elevatable_request(request: &UserControlRequest) -> bool {
    match request {
        UserControlRequest::StartLinkThroughput { .. }
        | UserControlRequest::StopLinkThroughput { .. } => false,
        UserControlRequest::SetVirtualIpRule { .. } | UserControlRequest::SetSubnetRule { .. } => {
            true
        }
        other => required_control_tier(other) == LocalApiAccessTier::Admin,
    }
}

/// Returns `true` when `session` is an Admin-tier session request eligible for
/// one-shot UAC elevation.
pub fn is_elevatable_session_request(session: &SessionRequest) -> bool {
    matches!(session, SessionRequest::Device { .. })
}

pub fn is_elevatable_payload(payload: &ElevatedControlPayload) -> bool {
    match payload {
        ElevatedControlPayload::Standard { request } => is_elevatable_request(request),
        ElevatedControlPayload::Session { session } => is_elevatable_session_request(session),
    }
}

/// Validates a 128-bit lowercase hexadecimal one-shot pipe token.
pub fn validate_pipe_token(token: &str) -> Result<&str, String> {
    if token.len() == ELEVATED_TOKEN_HEX_LEN
        && token
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        Ok(token)
    } else {
        Err("invalid elevated control token".to_owned())
    }
}

/// Formats the one-shot local Named Pipe path after validating `token`.
pub fn pipe_name_for_token(token: &str) -> Result<String, String> {
    let token = validate_pipe_token(token)?;
    Ok(format!("{ELEVATED_PIPE_PREFIX}{token}"))
}

/// Formats the command-line parameters passed to `ShellExecuteExW("runas")`.
/// Never carries secrets, credentials, or user payload data.
pub fn build_elevated_control_parameters(
    token: &str,
    service_name: &str,
    parent_pid: u32,
    parent_ctime: u64,
) -> Result<String, String> {
    let token = validate_pipe_token(token)?;
    validate_service_name(service_name)?;
    if parent_pid == 0 || parent_ctime == 0 {
        return Err("invalid elevated control parent identity".to_owned());
    }
    Ok(format!(
        "--elevated-control {token} --service-name {service_name} --parent-pid {parent_pid} --parent-ctime {parent_ctime}"
    ))
}

/// Parent half of the one-shot elevated relay exchange for any payload,
/// including streamed `EncryptedBackup` archives.
pub async fn exchange_parent_payload_over_stream<S>(
    mut stream: S,
    payload: &ElevatedControlPayload,
) -> Result<ElevatedControlReply, ElevatedControlError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if !is_elevatable_payload(payload) {
        return Err(ElevatedControlError::Failed(
            "此操作不支持一次性管理员提权".to_owned(),
        ));
    }
    write_json_frame_with_timeout(&mut stream, payload, WRITE_TIMEOUT)
        .await
        .map_err(|err| ElevatedControlError::Failed(format!("发送管理员请求失败：{err}")))?;

    let mut reader = FrameReader::new();
    let mut download: Option<archive::Receiver> = None;
    loop {
        let (kind, raw) = tokio::time::timeout(
            ELEVATED_RPC_TIMEOUT,
            reader.read_zeroizing_frame_with_limit(&mut stream, MAX_FRAME_BYTES),
        )
        .await
        .map_err(|_| ElevatedControlError::Failed("等待管理员操作结果超时".to_owned()))?
        .map_err(|err| ElevatedControlError::Failed(format!("读取管理员响应失败：{err}")))?;

        match kind {
            FrameKind::BinaryPayload => {
                let Some(receiver) = &mut download else {
                    return Err(ElevatedControlError::Failed(
                        "管理员助手返回了意外的二进制数据帧".to_owned(),
                    ));
                };
                if let Some(envelope) = receiver.push(&raw).map_err(|err| {
                    ElevatedControlError::Failed(format!("管理员助手返回的备份数据无效：{err}"))
                })? {
                    return Ok(ElevatedControlReply::Standard {
                        response: UserControlResponse::EncryptedBackup { envelope },
                    });
                }
            }
            FrameKind::ControlJson => {
                if download.is_some() {
                    return Err(ElevatedControlError::Failed(
                        "管理员助手在传输备份期间发送了意外的控制帧".to_owned(),
                    ));
                }
                let reply =
                    serde_json::from_slice::<ElevatedControlReply>(&raw).map_err(|err| {
                        ElevatedControlError::Failed(format!("解析管理员响应失败：{err}"))
                    })?;
                match reply {
                    ElevatedControlReply::ArchiveReady { length } => {
                        download = Some(archive::Receiver::new(length).map_err(|err| {
                            ElevatedControlError::Failed(format!(
                                "管理员助手返回的备份长度无效：{err}"
                            ))
                        })?);
                    }
                    other => return Ok(other),
                }
            }
        }
    }
}

/// Parent half of the one-shot elevated relay for standard `UserControlRequest`s.
pub async fn exchange_parent_over_stream<S>(
    stream: S,
    request: &UserControlRequest,
) -> Result<UserControlResponse, ElevatedControlError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let payload = ElevatedControlPayload::Standard {
        request: request.clone(),
    };
    match exchange_parent_payload_over_stream(stream, &payload).await? {
        ElevatedControlReply::Standard { response } => Ok(response),
        ElevatedControlReply::Error { message } => Err(ElevatedControlError::Failed(message)),
        other => Err(ElevatedControlError::Failed(format!(
            "管理员助手返回了意外的响应类型：{other:?}"
        ))),
    }
}

/// Parent half of the one-shot elevated relay for `SessionRequest`s (`Device`).
pub async fn exchange_parent_session_over_stream<S>(
    stream: S,
    session: &SessionRequest,
) -> Result<SessionReply, ElevatedControlError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let payload = ElevatedControlPayload::Session {
        session: session.clone(),
    };
    match exchange_parent_payload_over_stream(stream, &payload).await? {
        ElevatedControlReply::Session { reply } => Ok(reply),
        ElevatedControlReply::SessionRejected { code, message } => {
            Err(ElevatedControlError::Rejected { code, message })
        }
        ElevatedControlReply::Standard {
            response: UserControlResponse::CodedError { code, message },
        } => Err(ElevatedControlError::Rejected {
            code: Some(code),
            message,
        }),
        ElevatedControlReply::Standard {
            response: UserControlResponse::Error { message },
        } => Err(ElevatedControlError::Rejected {
            code: None,
            message,
        }),
        ElevatedControlReply::Error { message } => Err(ElevatedControlError::Failed(message)),
        other => Err(ElevatedControlError::Failed(format!(
            "管理员助手返回了意外的会话响应类型：{other:?}"
        ))),
    }
}

/// Elevated child half of the one-shot relay over a connected stream.
pub async fn serve_helper_over_stream<S, F, Fut>(mut stream: S, dispatch: F) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(ElevatedControlPayload) -> Fut,
    Fut: std::future::Future<Output = Result<ElevatedControlReply, String>>,
{
    let mut reader = FrameReader::new();
    let (kind, raw) = tokio::time::timeout(
        ELEVATED_CONNECT_TIMEOUT,
        reader.read_zeroizing_frame_with_limit(&mut stream, MAX_FRAME_BYTES),
    )
    .await
    .map_err(|_| "timed out reading elevated control request".to_owned())?
    .map_err(|err| format!("failed to read elevated control request: {err}"))?;
    if kind != FrameKind::ControlJson {
        return Err(format!("unexpected elevated control frame kind: {kind:?}"));
    }
    let payload: ElevatedControlPayload = serde_json::from_slice(&raw)
        .map_err(|err| format!("invalid elevated control request JSON: {err}"))?;
    drop(raw);

    let reply = if !is_elevatable_payload(&payload) {
        ElevatedControlReply::Standard {
            response: crate::local_api::error(
                LocalApiErrorCode::PermissionDenied,
                "this operation is not permitted for one-shot elevated relay",
            )
            .into(),
        }
    } else {
        match dispatch(payload).await {
            Ok(resp) => resp,
            Err(message) => ElevatedControlReply::Error { message },
        }
    };

    match reply {
        ElevatedControlReply::Standard {
            response: UserControlResponse::EncryptedBackup { envelope },
        } => {
            let length = envelope.len() as u64;
            if !archive::valid_length(length) {
                let err_reply = ElevatedControlReply::Error {
                    message: "invalid node archive length".to_owned(),
                };
                write_json_frame_with_timeout(&mut stream, &err_reply, WRITE_TIMEOUT)
                    .await
                    .map_err(|err| format!("failed to write elevated control error: {err}"))?;
            } else {
                let header = ElevatedControlReply::ArchiveReady { length };
                write_json_frame_with_timeout(&mut stream, &header, WRITE_TIMEOUT)
                    .await
                    .map_err(|err| format!("failed to write archive header: {err}"))?;
                for chunk in archive::chunks(envelope.as_bytes()) {
                    archive::write_chunk(&mut stream, chunk)
                        .await
                        .map_err(|err| format!("failed to write archive chunk: {err}"))?;
                }
            }
        }
        other => {
            write_json_frame_with_timeout(&mut stream, &other, WRITE_TIMEOUT)
                .await
                .map_err(|err| format!("failed to write elevated control response: {err}"))?;
        }
    }
    let _ = stream.shutdown().await;
    Ok(())
}

#[cfg(windows)]
mod win {
    use std::{
        ffi::OsStr,
        io,
        mem::size_of,
        os::windows::{
            ffi::OsStrExt,
            io::{AsRawHandle, FromRawHandle, RawHandle},
        },
        path::Path,
        sync::Arc,
        time::Duration,
    };

    use miocube_types::host_ipc::{UserControlRequest, UserControlResponse};
    use tokio::net::windows::named_pipe::NamedPipeServer;
    use windows::{
        Win32::{
            Foundation::{
                CloseHandle, ERROR_ACCESS_DENIED, ERROR_CANCELLED, ERROR_SUCCESS, FILETIME,
                GetLastError, HANDLE, HLOCAL, LUID, LocalFree,
            },
            Security::{
                AdjustTokenPrivileges,
                Authorization::{
                    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                    SDDL_REVISION_1,
                },
                GetTokenInformation, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
                PSECURITY_DESCRIPTOR, SE_DEBUG_NAME, SE_PRIVILEGE_ENABLED, SECURITY_ATTRIBUTES,
                TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION, TOKEN_PRIVILEGES,
                TOKEN_PRIVILEGES_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenUser,
            },
            Storage::FileSystem::{
                FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
            },
            System::{
                Pipes::{
                    CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeServerProcessId,
                    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
                },
                Threading::{
                    GetCurrentProcess, GetProcessId, GetProcessTimes, INFINITE, OpenProcess,
                    OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
                    QueryFullProcessImageNameW, WaitForSingleObject,
                },
            },
            UI::{
                Shell::{
                    SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
                },
                WindowsAndMessaging::SW_HIDE,
            },
        },
        core::{PCWSTR, PWSTR},
    };

    use super::{
        ELEVATED_CONNECT_TIMEOUT, ElevatedControlError, ElevatedControlPayload,
        ElevatedControlReply, build_elevated_control_parameters,
        exchange_parent_payload_over_stream, is_elevatable_payload, pipe_name_for_token,
        serve_helper_over_stream,
    };
    use crate::windows_service::{
        config::validate_service_name,
        ipc::{USER_COMPANION_IU_ACCESS_MASK, connect_named_pipe_with_retry},
        user_bridge::{ControlAckError, UserControlClient},
        user_protocol::{SessionReply, SessionRequest},
    };

    const MAX_REJECTED_ROGUE_CONNECTS: usize = 64;

    struct OwnedWinHandle(HANDLE);

    // SAFETY: Win32 process/token handles are kernel objects safe to move and share across threads.
    unsafe impl Send for OwnedWinHandle {}
    unsafe impl Sync for OwnedWinHandle {}

    impl Drop for OwnedWinHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: owned kernel handle created by Win32 API.
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    fn encode_wide(value: &str) -> Vec<u16> {
        OsStr::new(value)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// Strips any `\\?\` verbatim prefix before passing an executable path to
    /// `ShellExecuteExW` (avoids .NET/Shell quirks with extended-length paths).
    fn plain_exe_path(path: &Path) -> Result<Vec<u16>, String> {
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        const VERBATIM_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
        if wide.starts_with(&VERBATIM_PREFIX) && wide.len() >= 7 && wide[5] == b':' as u16 {
            wide.drain(..4);
        }
        if wide.contains(&0) || wide.is_empty() {
            return Err("invalid executable path".to_owned());
        }
        wide.push(0);
        Ok(wide)
    }

    fn process_creation_time(process: HANDLE) -> io::Result<u64> {
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        // SAFETY: all four FILETIME outputs are writable stack structs.
        unsafe { GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user) }
            .map_err(|err| io::Error::other(format!("GetProcessTimes failed: {err}")))?;
        let ctime = (creation.dwLowDateTime as u64) | ((creation.dwHighDateTime as u64) << 32);
        if ctime == 0 {
            return Err(io::Error::other(
                "GetProcessTimes returned zero creation time",
            ));
        }
        Ok(ctime)
    }

    fn process_image_path(process: HANDLE) -> io::Result<String> {
        let mut buf = vec![0u16; 4096];
        let mut len = buf.len() as u32;
        // SAFETY: `buf` is a writable UTF-16 buffer of length `len`.
        unsafe {
            QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
        }
        .map_err(|err| io::Error::other(format!("QueryFullProcessImageNameW failed: {err}")))?;
        Ok(String::from_utf16_lossy(&buf[..len as usize]))
    }

    fn current_process_identity() -> io::Result<(u32, u64)> {
        let pid = std::process::id();
        // SAFETY: pseudo-handle for current process is always valid.
        let ctime = process_creation_time(unsafe { GetCurrentProcess() })?;
        Ok((pid, ctime))
    }

    fn open_current_process_token() -> io::Result<OwnedWinHandle> {
        let mut token = HANDLE::default();
        // SAFETY: querying the current process's own primary token.
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
            .map_err(|err| io::Error::other(format!("OpenProcessToken failed: {err}")))?;
        Ok(OwnedWinHandle(token))
    }

    pub fn is_current_process_elevated() -> io::Result<bool> {
        let token = open_current_process_token()?;
        let mut elevation = TOKEN_ELEVATION::default();
        let mut needed = 0u32;
        // SAFETY: `elevation` is a writable `TOKEN_ELEVATION` struct.
        unsafe {
            GetTokenInformation(
                token.0,
                TokenElevation,
                Some((&raw mut elevation).cast()),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut needed,
            )
        }
        .map_err(|err| io::Error::other(format!("GetTokenInformation(TokenElevation): {err}")))?;
        Ok(elevation.TokenIsElevated != 0)
    }

    fn current_process_user_sid() -> io::Result<String> {
        let token = open_current_process_token()?;
        let mut needed = 0u32;
        // SAFETY: first call probes required buffer size.
        let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut needed) };
        if (needed as usize) < size_of::<TOKEN_USER>() {
            return Err(io::Error::last_os_error());
        }
        let mut buf = vec![0usize; (needed as usize).div_ceil(size_of::<usize>())];
        let buf_bytes = (buf.len() * size_of::<usize>()) as u32;
        // SAFETY: `buf` is pointer-aligned (`usize`) and holds at least `needed` bytes.
        unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                Some(buf.as_mut_ptr().cast()),
                buf_bytes,
                &mut needed,
            )
        }
        .map_err(|err| io::Error::other(format!("GetTokenInformation(TokenUser): {err}")))?;
        if (needed as usize) < size_of::<TOKEN_USER>() {
            return Err(io::Error::other("TOKEN_USER buffer unexpectedly short"));
        }
        // SAFETY: `buf` is aligned to `usize` (>= `align_of::<TOKEN_USER>()`) and initialized.
        let user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
        let mut sid_ptr = PWSTR::null();
        // SAFETY: `user.User.Sid` is valid for the lifetime of `buf`.
        unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid_ptr) }
            .map_err(|err| io::Error::other(format!("ConvertSidToStringSidW: {err}")))?;
        // SAFETY: `sid_ptr` is NUL-terminated and freed via `LocalFree`.
        let sid = unsafe {
            let mut len = 0usize;
            while *sid_ptr.0.add(len) != 0 {
                len += 1;
            }
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(sid_ptr.0, len));
            let _ = LocalFree(Some(HLOCAL(sid_ptr.0.cast())));
            text
        };
        miocube_types::host_ipc::operator_sid(&sid)
            .map_err(|err| io::Error::other(format!("invalid caller SID: {err}")))
    }

    fn create_private_one_shot_pipe(
        pipe_name: &str,
        user_sid: &str,
    ) -> io::Result<NamedPipeServer> {
        // Grant only client read/write mask (`0x0012019b`) — strictly excluding
        // `FILE_CREATE_PIPE_INSTANCE`, `WRITE_DAC`, and `WRITE_OWNER`.
        let sddl = format!(
            "D:P(A;;0x{mask:08x};;;{user_sid})(A;;0x{mask:08x};;;BA)",
            mask = USER_COMPANION_IU_ACCESS_MASK
        );
        let wide_sddl = encode_wide(&sddl);
        let wide_name = encode_wide(pipe_name);
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `wide_sddl` is NUL-terminated; `descriptor` is freed via `LocalFree`.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wide_sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .map_err(|err| io::Error::other(format!("SDDL parse failed: {err}")))?;

        let attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        // SAFETY: `wide_name` and `attrs` remain live for the duration of `CreateNamedPipeW`.
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(wide_name.as_ptr()),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                65536,
                65536,
                0,
                Some(&attrs),
            )
        };
        let last_err = handle.is_invalid().then(io::Error::last_os_error);
        // SAFETY: `descriptor.0` was allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        }
        if let Some(err) = last_err {
            return Err(err);
        }
        // SAFETY: `handle` is a fresh overlapped named pipe server handle; Mio takes ownership immediately.
        unsafe { NamedPipeServer::from_raw_handle(handle.0 as RawHandle) }
    }

    fn spawn_elevated_helper(
        exe_wide: Vec<u16>,
        params_wide: Vec<u16>,
    ) -> Result<(OwnedWinHandle, u32), ElevatedControlError> {
        let verb = encode_wide("runas");
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(exe_wide.as_ptr()),
            lpParameters: PCWSTR(params_wide.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        // SAFETY: all wide buffers remain live for the duration of `ShellExecuteExW`.
        let ok = unsafe { ShellExecuteExW(&mut info) };
        if ok.is_err() {
            // SAFETY: thread-local Win32 error set by failed `ShellExecuteExW`.
            let code = unsafe { GetLastError() };
            if code == ERROR_CANCELLED {
                return Err(ElevatedControlError::Cancelled);
            }
            return Err(ElevatedControlError::Failed(format!(
                "无法发起管理员授权（Win32 错误 {}）",
                code.0
            )));
        }
        if info.hProcess.is_invalid() {
            return Err(ElevatedControlError::Failed(
                "未能获取管理员助手进程句柄".to_owned(),
            ));
        }
        let process = OwnedWinHandle(info.hProcess);
        // SAFETY: `process.0` is an open process handle returned by `ShellExecuteExW`.
        let pid = unsafe { GetProcessId(process.0) };
        if pid == 0 {
            return Err(ElevatedControlError::Failed(
                "未能确认管理员助手进程 PID".to_owned(),
            ));
        }
        Ok((process, pid))
    }

    async fn run_elevated_control_payload(
        service_name: &str,
        payload: ElevatedControlPayload,
    ) -> Result<ElevatedControlReply, ElevatedControlError> {
        if !is_elevatable_payload(&payload) {
            return Err(ElevatedControlError::Failed(
                "此操作不支持一次性管理员提权".to_owned(),
            ));
        }
        validate_service_name(service_name).map_err(ElevatedControlError::Failed)?;

        let (parent_pid, parent_ctime) = current_process_identity()
            .map_err(|err| ElevatedControlError::Failed(format!("读取父进程身份失败：{err}")))?;
        let token = format!("{:032x}", rand::random::<u128>());
        let pipe_name = pipe_name_for_token(&token).map_err(ElevatedControlError::Failed)?;
        let params =
            build_elevated_control_parameters(&token, service_name, parent_pid, parent_ctime)
                .map_err(ElevatedControlError::Failed)?;
        let user_sid = current_process_user_sid()
            .map_err(|err| ElevatedControlError::Failed(format!("读取当前用户 SID 失败：{err}")))?;
        let server = create_private_one_shot_pipe(&pipe_name, &user_sid)
            .map_err(|err| ElevatedControlError::Failed(format!("创建私密提权管道失败：{err}")))?;

        let exe = std::env::current_exe()
            .map_err(|err| ElevatedControlError::Failed(format!("无法定位程序路径：{err}")))?;
        let exe_wide = plain_exe_path(&exe).map_err(ElevatedControlError::Failed)?;
        let params_wide = encode_wide(&params);

        let (process, child_pid) =
            tokio::task::spawn_blocking(move || spawn_elevated_helper(exe_wide, params_wide))
                .await
                .map_err(|err| {
                    ElevatedControlError::Failed(format!("管理员提权任务异常退出：{err}"))
                })??;

        // Retain `process` via Arc in this scope until AFTER `GetNamedPipeClientProcessId`
        // confirms `child_pid`, preventing OS PID recycling even if the helper exits early.
        let process = Arc::new(process);
        let watcher_handle = Arc::clone(&process);
        let (exit_tx, mut exit_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::task::spawn_blocking(move || {
            // SAFETY: `watcher_handle.0` stays valid for the lifetime of the `Arc`.
            let _ = unsafe { WaitForSingleObject(watcher_handle.0, INFINITE) };
            let _ = exit_tx.send(());
        });

        let deadline = tokio::time::Instant::now() + ELEVATED_CONNECT_TIMEOUT;
        let mut rejected_probes = 0usize;
        loop {
            tokio::select! {
                res = server.connect() => {
                    res.map_err(|err| ElevatedControlError::Failed(format!("管理员助手连接管道失败：{err}")))?;
                }
                _ = &mut exit_rx => {
                    return Err(ElevatedControlError::Failed(
                        "管理员助手在完成操作前已退出，请重试。".to_owned(),
                    ));
                }
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(ElevatedControlError::Failed(
                        "等待管理员助手连接超时，请重试。".to_owned(),
                    ));
                }
            }

            let mut connected_pid = 0u32;
            // SAFETY: `server` is a connected Windows Named Pipe server handle.
            let pid_ok = unsafe {
                GetNamedPipeClientProcessId(HANDLE(server.as_raw_handle()), &mut connected_pid)
            };
            if pid_ok.is_ok() && connected_pid == child_pid {
                break;
            }
            // Reject and disconnect rogue same-user probes WITHOUT dropping `server`,
            // so the `FILE_FLAG_FIRST_PIPE_INSTANCE` name can never be squatted.
            let _ = server.disconnect();
            rejected_probes += 1;
            if rejected_probes >= MAX_REJECTED_ROGUE_CONNECTS {
                return Err(ElevatedControlError::Failed(
                    "检测到异常的本地管道探测，已中止管理员授权。".to_owned(),
                ));
            }
        }
        drop(process);

        exchange_parent_payload_over_stream(server, &payload).await
    }

    /// Prompts UAC once to execute an Admin Conn #1 `UserControlRequest`.
    pub async fn run_elevated_control_request(
        service_name: &str,
        request: UserControlRequest,
    ) -> Result<UserControlResponse, ElevatedControlError> {
        match run_elevated_control_payload(
            service_name,
            ElevatedControlPayload::Standard { request },
        )
        .await?
        {
            ElevatedControlReply::Standard { response } => Ok(response),
            ElevatedControlReply::Error { message } => Err(ElevatedControlError::Failed(message)),
            other => Err(ElevatedControlError::Failed(format!(
                "管理员助手返回了意外的响应类型：{other:?}"
            ))),
        }
    }

    /// Prompts UAC once to execute an Admin Conn #1 `SessionRequest` (`Device`).
    pub async fn run_elevated_session_request(
        service_name: &str,
        session: SessionRequest,
    ) -> Result<SessionReply, ElevatedControlError> {
        match run_elevated_control_payload(
            service_name,
            ElevatedControlPayload::Session { session },
        )
        .await?
        {
            ElevatedControlReply::Session { reply } => Ok(reply),
            ElevatedControlReply::SessionRejected { code, message } => {
                Err(ElevatedControlError::Rejected { code, message })
            }
            ElevatedControlReply::Standard {
                response: UserControlResponse::CodedError { code, message },
            } => Err(ElevatedControlError::Rejected {
                code: Some(code),
                message,
            }),
            ElevatedControlReply::Standard {
                response: UserControlResponse::Error { message },
            } => Err(ElevatedControlError::Rejected {
                code: None,
                message,
            }),
            ElevatedControlReply::Error { message } => Err(ElevatedControlError::Failed(message)),
            other => Err(ElevatedControlError::Failed(format!(
                "管理员助手返回了意外的会话响应类型：{other:?}"
            ))),
        }
    }

    struct DebugPrivilegeGuard {
        token: OwnedWinHandle,
        luid: LUID,
        was_enabled: bool,
    }

    impl DebugPrivilegeGuard {
        fn enable() -> Result<Self, String> {
            let mut token = HANDLE::default();
            // SAFETY: querying current process token with adjust + query privileges.
            unsafe {
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                    &mut token,
                )
            }
            .map_err(|err| format!("OpenProcessToken(SeDebugPrivilege) failed: {err}"))?;
            let token = OwnedWinHandle(token);

            let mut luid = LUID::default();
            // SAFETY: `SE_DEBUG_NAME` is a valid static UTF-16 privilege name.
            unsafe { LookupPrivilegeValueW(PCWSTR::null(), SE_DEBUG_NAME, &mut luid) }
                .map_err(|err| format!("LookupPrivilegeValueW(SeDebugPrivilege) failed: {err}"))?;

            let new_state = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            let mut previous = TOKEN_PRIVILEGES::default();
            let mut return_len = 0u32;
            // SAFETY: `new_state` and `previous` are valid single-entry `TOKEN_PRIVILEGES` structs.
            unsafe {
                AdjustTokenPrivileges(
                    token.0,
                    false,
                    Some(&new_state),
                    std::mem::size_of::<TOKEN_PRIVILEGES>() as u32,
                    Some(&mut previous),
                    Some(&mut return_len),
                )
            }
            .map_err(|err| format!("AdjustTokenPrivileges(SeDebugPrivilege) failed: {err}"))?;
            // `AdjustTokenPrivileges` can return TRUE with `ERROR_NOT_ALL_ASSIGNED`.
            // SAFETY: reading thread-local Win32 error immediately after `AdjustTokenPrivileges`.
            let last_err = unsafe { GetLastError() };
            if last_err != ERROR_SUCCESS {
                return Err(format!(
                    "AdjustTokenPrivileges(SeDebugPrivilege) incomplete: {last_err:?}"
                ));
            }
            let was_enabled = previous.PrivilegeCount > 0
                && (previous.Privileges[0].Attributes.0 & SE_PRIVILEGE_ENABLED.0) != 0;
            Ok(Self {
                token,
                luid,
                was_enabled,
            })
        }
    }

    impl Drop for DebugPrivilegeGuard {
        fn drop(&mut self) {
            if self.was_enabled {
                return;
            }
            let revert = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: self.luid,
                    Attributes: TOKEN_PRIVILEGES_ATTRIBUTES(0),
                }],
            };
            // SAFETY: disabling the privilege we temporarily enabled on our own token.
            let _ =
                unsafe { AdjustTokenPrivileges(self.token.0, false, Some(&revert), 0, None, None) };
        }
    }

    fn open_parent_process_for_identity(server_pid: u32) -> Result<OwnedWinHandle, String> {
        // SAFETY: opening `server_pid` with query-only rights to verify creation time and image path.
        match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, server_pid) } {
            Ok(handle) => Ok(OwnedWinHandle(handle)),
            Err(err) if err.code() == ERROR_ACCESS_DENIED.to_hresult() => {
                // Over-the-Shoulder UAC runs the elevated helper under a separate
                // Administrator account whose token does not match the standard
                // user's default process DACL; temporarily enable SeDebugPrivilege
                // solely to open the parent handle for identity verification.
                let _debug_guard = DebugPrivilegeGuard::enable()?;
                // SAFETY: same query-only `OpenProcess` with temporary `SeDebugPrivilege`.
                unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, server_pid) }
                    .map(OwnedWinHandle)
                    .map_err(|retry_err| {
                        format!("OpenProcess(parent, SeDebugPrivilege) failed: {retry_err}")
                    })
            }
            Err(err) => Err(format!("OpenProcess(parent) failed: {err}")),
        }
    }

    fn verify_pipe_parent_process(
        pipe_handle: HANDLE,
        expected_pid: u32,
        expected_ctime: u64,
    ) -> Result<(), String> {
        if expected_pid == 0 || expected_ctime == 0 {
            return Err("missing expected parent identity".into());
        }
        let mut server_pid = 0u32;
        // SAFETY: `pipe_handle` is a connected client Named Pipe handle.
        unsafe { GetNamedPipeServerProcessId(pipe_handle, &mut server_pid) }
            .map_err(|err| format!("GetNamedPipeServerProcessId failed: {err}"))?;
        if server_pid != expected_pid {
            return Err(format!(
                "elevated pipe server PID mismatch: got {server_pid}, expected {expected_pid}"
            ));
        }
        let parent_proc = open_parent_process_for_identity(server_pid)?;
        let actual_ctime = process_creation_time(parent_proc.0)
            .map_err(|err| format!("failed to read parent creation time: {err}"))?;
        if actual_ctime != expected_ctime {
            return Err("elevated pipe server creation time mismatch".into());
        }
        let parent_image = process_image_path(parent_proc.0)
            .map_err(|err| format!("failed to read parent image path: {err}"))?;
        // SAFETY: pseudo-handle for current process is always valid.
        let self_image = process_image_path(unsafe { GetCurrentProcess() })
            .map_err(|err| format!("failed to read helper image path: {err}"))?;
        if !parent_image.eq_ignore_ascii_case(&self_image) {
            return Err("elevated pipe server executable path mismatch".into());
        }
        Ok(())
    }

    /// Entry point for `MioCube-Onboarding.exe --elevated-control <token> --service-name <svc> --parent-pid <pid> --parent-ctime <ctime>`.
    pub fn run_elevated_control_helper(
        token: &str,
        service_name: &str,
        parent_pid: u32,
        parent_ctime: u64,
    ) -> Result<(), String> {
        if !is_current_process_elevated()
            .map_err(|err| format!("failed to inspect elevation state: {err}"))?
        {
            return Err("elevated control helper requires an elevated administrator token".into());
        }
        let pipe_name = pipe_name_for_token(token)?;
        validate_service_name(service_name)?;
        if parent_pid == 0 || parent_ctime == 0 {
            return Err("invalid elevated control parent identity".into());
        }
        let service_name = service_name.to_owned();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| format!("failed to start elevated helper runtime: {err}"))?;

        runtime.block_on(async move {
            let client = connect_named_pipe_with_retry(&pipe_name, Duration::from_secs(3))
                .await
                .map_err(|err| format!("failed to connect elevated control pipe: {err}"))?;
            verify_pipe_parent_process(HANDLE(client.as_raw_handle()), parent_pid, parent_ctime)?;
            serve_helper_over_stream(client, move |payload| async move {
                match payload {
                    ElevatedControlPayload::Standard { request } => {
                        UserControlClient::call_elevated_once_named_pipe(&service_name, request)
                            .await
                            .map(|response| ElevatedControlReply::Standard { response })
                            .map_err(|err| err.to_string())
                    }
                    ElevatedControlPayload::Session { session } => {
                        match UserControlClient::call_elevated_session_once_named_pipe(
                            &service_name,
                            session,
                        )
                        .await
                        {
                            Ok(reply) => Ok(ElevatedControlReply::Session { reply }),
                            Err(ControlAckError::Rejected { code, message }) => {
                                Ok(ElevatedControlReply::SessionRejected {
                                    code: Some(code),
                                    message,
                                })
                            }
                            Err(ControlAckError::Failed(message)) => {
                                Ok(ElevatedControlReply::SessionRejected {
                                    code: None,
                                    message,
                                })
                            }
                            Err(ControlAckError::Ipc(err)) => Err(err.to_string()),
                        }
                    }
                }
            })
            .await
        })
    }
}

#[cfg(windows)]
pub use win::{
    is_current_process_elevated, run_elevated_control_helper, run_elevated_control_request,
    run_elevated_session_request,
};

#[cfg(test)]
mod tests {
    use super::*;
    use miocube_types::host_ipc::{AclService, NodeRunId};
    use miocube_types::links::LinkThroughputMode;

    #[test]
    fn allowlist_permits_admin_and_remote_vn_rules_but_excludes_streaming_and_readonly() {
        assert!(is_elevatable_request(&UserControlRequest::CreateTeam {
            alias: None,
        }));
        assert!(is_elevatable_request(&UserControlRequest::JoinTeam {
            invitation_text: "miocube://example".into(),
            alias: None,
        }));
        assert!(is_elevatable_request(
            &UserControlRequest::AcknowledgeRecoverySaved
        ));
        assert!(is_elevatable_request(
            &UserControlRequest::SetVirtualNetworkPool {
                ipv4_cidr: "100.64.0.0/10".into(),
                ula_prefix: None,
            }
        ));
        assert!(!is_elevatable_request(&UserControlRequest::GetUiSnapshot));
        assert!(!is_elevatable_request(&UserControlRequest::PauseNetwork));
        assert!(!is_elevatable_request(
            &UserControlRequest::SetLocalServiceEnabled {
                service: AclService::DesktopStream,
                enabled: true,
            }
        ));
        assert!(!is_elevatable_request(
            &UserControlRequest::StartLinkThroughput {
                peer: "peer".into(),
                token: 1,
                mode: LinkThroughputMode::Channel1,
            }
        ));
        assert!(is_elevatable_session_request(&SessionRequest::Device {
            run_id: NodeRunId([1; 16]),
            action: super::super::user_protocol::DeviceConfirmation::List,
        }));
        assert!(!is_elevatable_session_request(&SessionRequest::Snapshot));
    }

    #[test]
    fn validates_tokens_and_command_parameters_strictly() {
        let token = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            pipe_name_for_token(token).unwrap(),
            format!(r"\\.\pipe\MioCube.ElevatedAction.{token}")
        );
        assert_eq!(
            build_elevated_control_parameters(token, "MioCubeHostService", 4242, 13370001).unwrap(),
            format!(
                "--elevated-control {token} --service-name MioCubeHostService --parent-pid 4242 --parent-ctime 13370001"
            )
        );
        for bad in ["", "short", "0123456789ABCDEF0123456789ABCDEF", "../escape"] {
            assert!(validate_pipe_token(bad).is_err(), "{bad}");
        }
        assert!(build_elevated_control_parameters(token, "bad name", 4242, 13370001).is_err());
        assert!(build_elevated_control_parameters(token, "MioCubeHostService", 0, 1).is_err());
        assert!(build_elevated_control_parameters(token, "MioCubeHostService", 1, 0).is_err());
    }

    #[tokio::test]
    async fn parent_and_helper_exchange_admin_request_over_duplex_stream() {
        let (parent_io, helper_io) = tokio::io::duplex(64 * 1024);
        let helper = tokio::spawn(async move {
            serve_helper_over_stream(helper_io, |payload| async move {
                assert!(matches!(
                    payload,
                    ElevatedControlPayload::Standard {
                        request: UserControlRequest::AcknowledgeRecoverySaved
                    }
                ));
                Ok(ElevatedControlReply::Standard {
                    response: UserControlResponse::Ok,
                })
            })
            .await
        });
        let response =
            exchange_parent_over_stream(parent_io, &UserControlRequest::AcknowledgeRecoverySaved)
                .await
                .unwrap();
        assert!(matches!(response, UserControlResponse::Ok));
        helper.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn parent_and_helper_stream_encrypted_backup_archive_over_duplex() {
        let (parent_io, helper_io) = tokio::io::duplex(64 * 1024);
        let large_envelope = format!("{{\"backup\":\"{}\"}}", "a".repeat(150_000));
        let expected = large_envelope.clone();
        let helper = tokio::spawn(async move {
            serve_helper_over_stream(helper_io, |payload| async move {
                assert!(matches!(
                    payload,
                    ElevatedControlPayload::Standard {
                        request: UserControlRequest::PrepareEncryptedBackup { .. }
                    }
                ));
                Ok(ElevatedControlReply::Standard {
                    response: UserControlResponse::EncryptedBackup {
                        envelope: large_envelope.into(),
                    },
                })
            })
            .await
        });
        let response = exchange_parent_over_stream(
            parent_io,
            &UserControlRequest::PrepareEncryptedBackup {
                passphrase: "test passphrase".to_owned().into(),
            },
        )
        .await
        .unwrap();
        match response {
            UserControlResponse::EncryptedBackup { envelope } => {
                assert_eq!(envelope.as_str(), expected);
            }
            other => panic!("expected EncryptedBackup, got {other:?}"),
        }
        helper.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn parent_and_helper_exchange_device_session_request_over_duplex() {
        let (parent_io, helper_io) = tokio::io::duplex(64 * 1024);
        let run_id = NodeRunId([7; 16]);
        let req = SessionRequest::Device {
            run_id,
            action: super::super::user_protocol::DeviceConfirmation::List,
        };
        let helper = tokio::spawn(async move {
            serve_helper_over_stream(helper_io, |payload| async move {
                assert!(matches!(
                    payload,
                    ElevatedControlPayload::Session {
                        session: SessionRequest::Device { run_id: got, .. }
                    } if got == run_id
                ));
                Ok(ElevatedControlReply::Session {
                    reply: SessionReply::Device {
                        run_id,
                        view: serde_json::json!({ "pending": [] }),
                    },
                })
            })
            .await
        });
        let reply = exchange_parent_session_over_stream(parent_io, &req)
            .await
            .unwrap();
        assert!(matches!(
            reply,
            SessionReply::Device { run_id: got, .. } if got == run_id
        ));
        helper.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn parent_preserves_coded_session_rejection_over_duplex() {
        let (parent_io, helper_io) = tokio::io::duplex(64 * 1024);
        let run_id = NodeRunId([9; 16]);
        let req = SessionRequest::Device {
            run_id,
            action: super::super::user_protocol::DeviceConfirmation::List,
        };
        let helper = tokio::spawn(async move {
            serve_helper_over_stream(helper_io, |_| async move {
                Ok(ElevatedControlReply::SessionRejected {
                    code: Some("conflict".to_owned()),
                    message: "operation already resolved".to_owned(),
                })
            })
            .await
        });
        let err = exchange_parent_session_over_stream(parent_io, &req)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ElevatedControlError::Rejected {
                code: Some(ref code),
                ref message,
            } if code == "conflict" && message == "operation already resolved"
        ));
        helper.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn helper_rejects_disallowed_request_even_if_sent_directly() {
        let (mut parent_io, helper_io) = tokio::io::duplex(64 * 1024);
        let helper = tokio::spawn(async move {
            serve_helper_over_stream(helper_io, |_payload| async move {
                panic!("disallowed request must never reach dispatch");
            })
            .await
        });
        write_json_frame_with_timeout(
            &mut parent_io,
            &ElevatedControlPayload::Standard {
                request: UserControlRequest::PauseNetwork,
            },
            WRITE_TIMEOUT,
        )
        .await
        .unwrap();
        let mut reader = FrameReader::new();
        let (_, payload) = reader
            .read_zeroizing_frame_with_limit(&mut parent_io, MAX_FRAME_BYTES)
            .await
            .unwrap();
        let reply: ElevatedControlReply = serde_json::from_slice(&payload).unwrap();
        assert!(matches!(
            reply,
            ElevatedControlReply::Standard {
                response: UserControlResponse::CodedError { ref code, .. }
            } if code == "permission_denied"
        ));
        helper.await.unwrap().unwrap();
    }
}

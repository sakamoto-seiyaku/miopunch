//! Local handoff shared by the host and its Explorer COM command.

pub fn pipe_name(sid: &str, profile: Option<&str>) -> String {
    match profile {
        Some(profile) => format!(r"\\.\pipe\MioCube.Share.{sid}.{profile}"),
        None => format!(r"\\.\pipe\MioCube.Share.{sid}"),
    }
}

#[cfg(any(windows, test))]
fn finish_submission(
    accepted: bool,
    error: Option<&str>,
    restore: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if !accepted {
        return Err(error.unwrap_or("MioCube 未接管分享").to_owned());
    }
    // The host has already accepted the selection; restoring its window is
    // independent of the handoff result.
    let _ = restore();
    Ok(())
}

#[cfg(windows)]
mod imp {
    use serde_json::{Value, json};
    use std::{
        ffi::OsString,
        fs::File,
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            io::{AsRawHandle, FromRawHandle},
        },
        path::{Path, PathBuf},
        time::{Duration, Instant},
    };
    use windows::{
        Win32::{
            Foundation::{
                CloseHandle, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, HANDLE,
                HLOCAL, LocalFree, WAIT_OBJECT_0,
            },
            Security::{
                Authorization::{
                    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                },
                GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
                TOKEN_USER, TokenUser,
            },
            Storage::FileSystem::{
                CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
                FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_NONE, OPEN_EXISTING,
                PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
            },
            System::{
                IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
                Pipes::{
                    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe,
                    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
                },
                Threading::{
                    CreateEventW, GetCurrentProcess, INFINITE, OpenProcessToken,
                    WaitForSingleObject,
                },
            },
        },
        core::{PCWSTR, PWSTR},
    };

    const FRAME_LIMIT: usize = 1024 * 1024;
    const HANDOFF_WAIT: Duration = Duration::from_secs(60);
    const SERVER_READ_WAIT: Duration = Duration::from_secs(5);
    const SERVER_WRITE_WAIT: Duration = Duration::from_secs(5);
    const SERVER_DRAIN_WAIT: Duration = Duration::from_secs(2);

    struct EventHandle(HANDLE);

    impl EventHandle {
        fn new() -> Result<Self, String> {
            // SAFETY: creates an unnamed manual-reset unsignaled event owned by Self.
            unsafe { CreateEventW(None, true, false, None) }
                .map(Self)
                .map_err(|e| format!("无法创建命名管道事件：{e}"))
        }
    }

    impl Drop for EventHandle {
        fn drop(&mut self) {
            // SAFETY: handle is owned by Self and closed exactly once.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    pub struct Request {
        pub paths: Vec<PathBuf>,
    }

    #[derive(Clone, Copy)]
    pub struct HostLaunch<'a> {
        pub executable: &'a Path,
        pub data_dir: Option<&'a Path>,
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    pub fn user_sid() -> Result<String, String> {
        // SAFETY: the token and returned LocalAlloc string are released below.
        unsafe {
            let mut token = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
                .map_err(|e| e.to_string())?;
            let result = (|| {
                let mut size = 0;
                let _ = GetTokenInformation(token, TokenUser, None, 0, &mut size);
                let mut data = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
                GetTokenInformation(
                    token,
                    TokenUser,
                    Some(data.as_mut_ptr().cast()),
                    size,
                    &mut size,
                )
                .map_err(|e| e.to_string())?;
                let user = &*(data.as_ptr().cast::<TOKEN_USER>());
                let mut text = PWSTR::null();
                ConvertSidToStringSidW(user.User.Sid, &mut text).map_err(|e| e.to_string())?;
                let sid = text.to_string().map_err(|e| e.to_string());
                LocalFree(Some(HLOCAL(text.0.cast())));
                sid
            })();
            let _ = CloseHandle(token);
            result
        }
    }

    fn pipe_name_for(sid: &str, profile: Option<&str>) -> Vec<u16> {
        wide(&super::pipe_name(sid, profile))
    }

    fn spawn_host(host: HostLaunch<'_>, action: &str) -> Result<(), String> {
        let mut command = std::process::Command::new(host.executable);
        if let Some(dir) = host.data_dir {
            command.arg("--data-dir").arg(dir);
        }
        command
            .arg("--share-host")
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("{action}：{e}"))
    }

    pub struct Server(File);

    impl Server {
        pub fn create_for_profile(profile: Option<&str>) -> windows::core::Result<Self> {
            let sid = user_sid().map_err(|error| {
                windows::core::Error::new(windows::Win32::Foundation::E_FAIL, error)
            })?;
            let name = pipe_name_for(&sid, profile);
            let sddl = wide(&format!("D:P(A;;GA;;;{sid})"));
            // SAFETY: descriptor and attributes live through pipe creation;
            // the kernel copies the descriptor. File owns the returned handle.
            unsafe {
                let mut descriptor = PSECURITY_DESCRIPTOR::default();
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(sddl.as_ptr()),
                    1,
                    &mut descriptor,
                    None,
                )?;
                let attributes = SECURITY_ATTRIBUTES {
                    nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: descriptor.0,
                    bInheritHandle: false.into(),
                };
                let handle = CreateNamedPipeW(
                    PCWSTR(name.as_ptr()),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                    PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    65536,
                    65536,
                    0,
                    Some(&attributes),
                );
                // Preserve CreateNamedPipe's error before LocalFree can replace
                // the thread's last-error value.
                let result = if handle.is_invalid() {
                    Err(windows::core::Error::from_thread())
                } else {
                    Ok(Self(File::from_raw_handle(handle.0)))
                };
                LocalFree(Some(HLOCAL(descriptor.0)));
                result
            }
        }

        pub fn serve(
            &mut self,
            mut receive: impl FnMut(Request) -> Result<(), String>,
        ) -> Result<(), String> {
            loop {
                let handle = HANDLE(self.0.as_raw_handle());
                if let Err(error) = connect_named_pipe(handle) {
                    let code = error.code().0 as u32;
                    if code == 0x800700E8 || code == ERROR_BROKEN_PIPE.to_hresult().0 as u32 {
                        // client closed before accept
                        unsafe {
                            let _ = DisconnectNamedPipe(handle);
                        }
                        continue;
                    }
                    return Err(error.to_string());
                }
                let read_deadline = Instant::now() + SERVER_READ_WAIT;
                let result = read_frame(handle, read_deadline)
                    .and_then(decode_request)
                    .and_then(&mut receive);
                let response = match result {
                    Ok(()) => json!({"accepted":true}),
                    Err(e) => json!({"accepted":false,"error":e}),
                };
                let write_deadline = Instant::now() + SERVER_WRITE_WAIT;
                if write_frame(handle, &response, write_deadline).is_ok() {
                    // Wait briefly for the client to finish reading the ack and
                    // close its handle without blocking indefinitely like
                    // FlushFileBuffers would against a stalled peer.
                    wait_client_close(handle, Instant::now() + SERVER_DRAIN_WAIT);
                }
                // SAFETY: disconnect only this completed local handoff.
                unsafe {
                    let _ = DisconnectNamedPipe(handle);
                }
            }
        }
    }

    pub fn submit(request: &Request, executable: Option<&Path>) -> Result<(), String> {
        submit_for_profile(
            request,
            None,
            executable.map(|executable| HostLaunch {
                executable,
                data_dir: None,
            }),
        )
    }

    pub fn submit_for_profile(
        request: &Request,
        profile: Option<&str>,
        launch: Option<HostLaunch<'_>>,
    ) -> Result<(), String> {
        if request.paths.is_empty() {
            return Err("没有可分享的文件".into());
        }
        let paths: Vec<Vec<u16>> = request
            .paths
            .iter()
            .map(|p| p.as_os_str().encode_wide().collect())
            .collect();
        let payload = json!({"paths":paths});
        let sid = user_sid()?;
        let name = pipe_name_for(&sid, profile);
        let mut started = false;
        let deadline = Instant::now() + HANDOFF_WAIT;
        let file = loop {
            // SAFETY: valid nul-terminated pipe name; File owns the returned handle.
            match unsafe {
                CreateFileW(
                    PCWSTR(name.as_ptr()),
                    (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    None,
                )
            } {
                Ok(handle) => break unsafe { File::from_raw_handle(handle.0) },
                Err(error) => {
                    let code = error.code().0 as u32;
                    if !matches!(code, 0x80070002 | 0x800700E7) || Instant::now() >= deadline {
                        return Err(format!("无法交给 MioCube：{error}"));
                    }
                    if code == 0x80070002
                        && !started
                        && let Some(host) = launch
                    {
                        spawn_host(host, "无法打开 MioCube")?;
                        started = true;
                    }
                    std::thread::sleep(Duration::from_millis(30));
                }
            }
        };
        let handle = HANDLE(file.as_raw_handle());
        write_frame(handle, &payload, deadline)?;
        let response = read_frame(handle, deadline)?;
        super::finish_submission(
            response["accepted"] == true,
            response["error"].as_str(),
            || {
                if !started && let Some(host) = launch {
                    // NSH's ordinary second-instance path restores a hidden window.
                    // This launch deliberately skips WinRT share activation processing.
                    spawn_host(host, "无法显示 MioCube")
                } else {
                    Ok(())
                }
            },
        )
    }

    fn decode_request(value: Value) -> Result<Request, String> {
        let encoded = value["paths"].as_array().ok_or("缺少分享选集")?;
        if encoded.is_empty() || encoded.len() > 4096 {
            return Err("分享选集数量不受支持".into());
        }
        let paths = encoded
            .iter()
            .map(|item| {
                let units: Vec<u16> =
                    serde_json::from_value(item.clone()).map_err(|e| e.to_string())?;
                if units.contains(&0) {
                    return Err("文件路径含有空字符".into());
                }
                let path = PathBuf::from(OsString::from_wide(&units));
                if !path.is_absolute() {
                    return Err("分享来源不是完整路径".into());
                }
                Ok(path)
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Request { paths })
    }

    unsafe fn cancel_and_drain_overlapped(handle: HANDLE, overlapped: &OVERLAPPED) {
        let _ = unsafe { CancelIoEx(handle, Some(overlapped)) };
        let mut transferred = 0u32;
        let _ = unsafe { GetOverlappedResult(handle, overlapped, &mut transferred, true) };
    }

    fn connect_named_pipe(handle: HANDLE) -> windows::core::Result<()> {
        let event = EventHandle::new()
            .map_err(|msg| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, msg))?;
        let mut overlapped = OVERLAPPED {
            hEvent: event.0,
            ..Default::default()
        };
        // SAFETY: handle is an overlapped named pipe server handle; overlapped
        // and event remain alive until GetOverlappedResult completes.
        match unsafe { ConnectNamedPipe(handle, Some(&mut overlapped)) } {
            Ok(()) => Ok(()),
            Err(error) if error.code() == ERROR_PIPE_CONNECTED.to_hresult() => Ok(()),
            Err(error) if error.code() == ERROR_IO_PENDING.to_hresult() => {
                let wait = unsafe { WaitForSingleObject(event.0, INFINITE) };
                if wait != WAIT_OBJECT_0 {
                    unsafe { cancel_and_drain_overlapped(handle, &overlapped) };
                    return Err(windows::core::Error::from_thread());
                }
                let mut transferred = 0u32;
                unsafe { GetOverlappedResult(handle, &overlapped, &mut transferred, false) }
            }
            Err(error) => Err(error),
        }
    }

    fn wait_overlapped(
        handle: HANDLE,
        event: &EventHandle,
        overlapped: &OVERLAPPED,
        deadline: Instant,
        label: &str,
    ) -> Result<u32, String> {
        // Never return early before kernel completion or CancelIoEx + blocking
        // GetOverlappedResult drain, even if `deadline` has already expired.
        let timeout_ms = deadline
            .checked_duration_since(Instant::now())
            .map_or(0, |remaining| {
                remaining.as_millis().min(u32::MAX as u128 - 1) as u32
            });
        // SAFETY: event belongs to the active overlapped operation on handle.
        let wait = unsafe { WaitForSingleObject(event.0, timeout_ms) };
        let mut transferred = 0u32;
        if wait == WAIT_OBJECT_0 {
            unsafe { GetOverlappedResult(handle, overlapped, &mut transferred, false) }
                .map_err(|e| format!("{label}：{e}"))?;
            Ok(transferred)
        } else {
            // Cancel and wait until the kernel releases the stack OVERLAPPED and buffer.
            unsafe { cancel_and_drain_overlapped(handle, overlapped) };
            Err(format!("{label}：超时"))
        }
    }

    fn read_exact_deadline(
        handle: HANDLE,
        mut buf: &mut [u8],
        deadline: Instant,
    ) -> Result<(), String> {
        let label = "分享交接读取失败";
        while !buf.is_empty() {
            if Instant::now() >= deadline {
                return Err(format!("{label}：超时"));
            }
            let event = EventHandle::new()?;
            let mut overlapped = OVERLAPPED {
                hEvent: event.0,
                ..Default::default()
            };
            // SAFETY: handle is overlapped; buf and overlapped stay pinned on the
            // stack until GetOverlappedResult returns.
            let transferred =
                match unsafe { ReadFile(handle, Some(buf), None, Some(&mut overlapped)) } {
                    Ok(()) => {
                        let mut transferred = 0u32;
                        unsafe { GetOverlappedResult(handle, &overlapped, &mut transferred, true) }
                            .map_err(|e| format!("{label}：{e}"))?;
                        transferred
                    }
                    Err(error) if error.code() == ERROR_IO_PENDING.to_hresult() => {
                        wait_overlapped(handle, &event, &overlapped, deadline, label)?
                    }
                    Err(error) => return Err(format!("{label}：{error}")),
                } as usize;
            if transferred == 0 {
                return Err(format!("{label}：对端已关闭"));
            }
            buf = &mut buf[transferred..];
        }
        Ok(())
    }

    fn write_all_deadline(handle: HANDLE, mut buf: &[u8], deadline: Instant) -> Result<(), String> {
        let label = "分享交接写入失败";
        while !buf.is_empty() {
            if Instant::now() >= deadline {
                return Err(format!("{label}：超时"));
            }
            let event = EventHandle::new()?;
            let mut overlapped = OVERLAPPED {
                hEvent: event.0,
                ..Default::default()
            };
            // SAFETY: handle is overlapped; buf and overlapped stay alive until
            // GetOverlappedResult returns.
            let transferred =
                match unsafe { WriteFile(handle, Some(buf), None, Some(&mut overlapped)) } {
                    Ok(()) => {
                        let mut transferred = 0u32;
                        unsafe { GetOverlappedResult(handle, &overlapped, &mut transferred, true) }
                            .map_err(|e| format!("{label}：{e}"))?;
                        transferred
                    }
                    Err(error) if error.code() == ERROR_IO_PENDING.to_hresult() => {
                        wait_overlapped(handle, &event, &overlapped, deadline, label)?
                    }
                    Err(error) => return Err(format!("{label}：{error}")),
                } as usize;
            if transferred == 0 {
                return Err(format!("{label}：写入长度为 0"));
            }
            buf = &buf[transferred..];
        }
        Ok(())
    }

    fn wait_client_close(handle: HANDLE, deadline: Instant) {
        let mut probe = [0u8; 1];
        let _ = read_exact_deadline(handle, &mut probe, deadline);
    }

    fn read_frame(handle: HANDLE, deadline: Instant) -> Result<Value, String> {
        let mut size = [0; 4];
        read_exact_deadline(handle, &mut size, deadline)?;
        let size = u32::from_le_bytes(size) as usize;
        if size == 0 || size > FRAME_LIMIT {
            return Err("分享选集过大".into());
        }
        let mut bytes = vec![0; size];
        read_exact_deadline(handle, &mut bytes, deadline)?;
        serde_json::from_slice(&bytes).map_err(|e| e.to_string())
    }

    fn write_frame(handle: HANDLE, value: &Value, deadline: Instant) -> Result<(), String> {
        let data = serde_json::to_vec(value).map_err(|e| e.to_string())?;
        if data.len() > FRAME_LIMIT {
            return Err("分享选集过大".into());
        }
        write_all_deadline(handle, &(data.len() as u32).to_le_bytes(), deadline)?;
        write_all_deadline(handle, &data, deadline)
    }
}

#[cfg(windows)]
pub use imp::*;

#[cfg(test)]
mod tests {
    use super::{finish_submission, pipe_name};

    #[test]
    fn accepted_handoff_survives_window_restore_failure() {
        assert!(finish_submission(true, None, || Err("restore failed".into())).is_ok());
        assert_eq!(
            finish_submission(false, Some("not accepted"), || panic!("must not restore"))
                .unwrap_err(),
            "not accepted"
        );
        assert_eq!(
            finish_submission(false, None, || panic!("must not restore")).unwrap_err(),
            "MioCube 未接管分享"
        );
    }

    #[test]
    fn formats_default_and_profile_scoped_pipe_names() {
        assert_eq!(
            pipe_name("S-1-5-21-100", None),
            r"\\.\pipe\MioCube.Share.S-1-5-21-100"
        );
        assert_eq!(
            pipe_name("S-1-5-21-100", Some("miocube-link-1130-a")),
            r"\\.\pipe\MioCube.Share.S-1-5-21-100.miocube-link-1130-a"
        );
    }
}

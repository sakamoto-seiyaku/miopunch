//! Local handoff shared by the host and its Explorer COM command.

/// Default Explorer activation accepts the current profile owner. An explicit
/// CLI choice must match its actual runtime, not merely its startup arguments.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum ShareHost {
    #[default]
    Default,
    Standalone,
    Service(String),
}

impl ShareHost {
    /// Call again at adoption if the request crosses a worker queue.
    pub fn check(&self, actual: &Self) -> Result<(), String> {
        let matches = match (self, actual) {
            (Self::Default, _) | (Self::Standalone, Self::Standalone) => true,
            (Self::Service(expected), Self::Service(name)) => expected.eq_ignore_ascii_case(name),
            _ => false,
        };
        if matches {
            Ok(())
        } else {
            Err("当前分享接收方与指定的 MioCube 宿主不匹配".into())
        }
    }

    #[cfg(any(windows, test))]
    fn launch_args(&self) -> Vec<&str> {
        match self {
            Self::Default => vec![],
            Self::Standalone => vec!["--standalone"],
            Self::Service(name) => vec!["--service-name", name],
        }
    }
}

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

#[cfg(any(windows, test))]
mod wire {
    use super::ShareHost;
    use std::borrow::Cow;

    pub(super) const FRAME_LIMIT: usize = 1024 * 1024;
    const MAX_PATHS: usize = 4096;
    const TOO_LARGE: &str = "分享选集过大";
    const INVALID: &str = "无效的分享选集";
    pub(super) const PROBE: &[u8; 4] = b"MCP1";

    // Explicit destinations wrap either a probe or selection in MCH1,
    // followed by a byte count and ASCII name (zero means standalone).
    fn valid_service(name: &str) -> bool {
        (1..=64).contains(&name.len())
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
    }

    pub(super) fn target<'a>(host: &ShareHost, payload: &'a [u8]) -> Result<Cow<'a, [u8]>, String> {
        if payload.len() > FRAME_LIMIT {
            return Err(TOO_LARGE.into());
        }
        let name = match host {
            ShareHost::Default => return Ok(Cow::Borrowed(payload)),
            ShareHost::Standalone => "",
            ShareHost::Service(name) if valid_service(name) => name,
            ShareHost::Service(_) => return Err("无效的分享服务名称".into()),
        };
        if payload.len() > FRAME_LIMIT - 5 - name.len() {
            return Err(TOO_LARGE.into());
        }
        let mut bytes = Vec::with_capacity(5 + name.len() + payload.len());
        bytes.extend_from_slice(b"MCH1");
        bytes.push(name.len() as u8);
        bytes.extend_from_slice(name.as_bytes());
        bytes.extend_from_slice(payload);
        Ok(Cow::Owned(bytes))
    }

    pub(super) fn check_target(
        input: &[u8],
        current: impl FnOnce() -> Result<ShareHost, String>,
    ) -> Result<(ShareHost, &[u8]), String> {
        if input.len() > FRAME_LIMIT {
            return Err(TOO_LARGE.into());
        }
        let Some(rest) = input.strip_prefix(b"MCH1") else {
            return Ok((ShareHost::Default, input));
        };
        let (&len, rest) = rest.split_first().ok_or(INVALID)?;
        let (raw, payload) = rest.split_at_checked(len.into()).ok_or(INVALID)?;
        let required = if raw.is_empty() {
            ShareHost::Standalone
        } else {
            let name = std::str::from_utf8(raw).map_err(|_| INVALID)?;
            if !valid_service(name) {
                return Err(INVALID.into());
            }
            ShareHost::Service(name.into())
        };
        required.check(&current()?)?;
        Ok((required, payload))
    }

    pub(super) enum Message<P> {
        Probe,
        Selection {
            owner: Option<[u8; 16]>,
            paths: Vec<P>,
        },
    }

    fn check_count(count: usize) -> Result<(), String> {
        if !(1..=MAX_PATHS).contains(&count) {
            return Err("分享选集数量不受支持".into());
        }
        Ok(())
    }

    // Magic, optional temporary owner generation, u32 count, then repeated
    // (u32 code-unit count, UTF-16 units). All integers are little-endian.
    pub(super) fn encode<I: Iterator<Item = u16>>(
        paths: impl ExactSizeIterator<Item = I>,
        owner: Option<[u8; 16]>,
    ) -> Result<Vec<u8>, String> {
        check_count(paths.len())?;
        let mut bytes = Vec::new();
        if let Some(owner) = owner {
            bytes.extend_from_slice(b"MCT1");
            bytes.extend_from_slice(&owner);
        } else {
            bytes.extend_from_slice(b"MCS1");
        }
        bytes.extend_from_slice(&(paths.len() as u32).to_le_bytes());
        for path in paths {
            let start = bytes.len();
            if start > FRAME_LIMIT - 4 {
                return Err(TOO_LARGE.into());
            }
            bytes.extend_from_slice(&[0; 4]);
            for unit in path {
                if unit == 0 {
                    return Err("文件路径含有空字符".into());
                }
                if bytes.len() > FRAME_LIMIT - 2 {
                    return Err(TOO_LARGE.into());
                }
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            let units = (bytes.len() - start - 4) / 2;
            if units == 0 {
                return Err(INVALID.into());
            }
            bytes[start..start + 4].copy_from_slice(&(units as u32).to_le_bytes());
        }
        Ok(bytes)
    }

    fn take<const N: usize>(input: &mut &[u8]) -> Result<[u8; N], String> {
        let (head, rest) = input.split_first_chunk::<N>().ok_or(INVALID)?;
        *input = rest;
        Ok(*head)
    }

    pub(super) fn decode<P>(
        mut input: &[u8],
        mut path: impl FnMut(&[u16]) -> Result<P, String>,
    ) -> Result<Message<P>, String> {
        if input.len() > FRAME_LIMIT {
            return Err(TOO_LARGE.into());
        }
        if input == PROBE {
            return Ok(Message::Probe);
        }
        let owner = match &take::<4>(&mut input)? {
            b"MCS1" => None,
            b"MCT1" => Some(take::<16>(&mut input)?),
            _ => return Err(INVALID.into()),
        };
        let count = u32::from_le_bytes(take(&mut input)?) as usize;
        check_count(count)?;
        let mut paths = Vec::with_capacity(count);
        let mut units = Vec::new();
        for _ in 0..count {
            let len = u32::from_le_bytes(take(&mut input)?) as usize;
            if len == 0 || len > input.len() / 2 {
                return Err(INVALID.into());
            }
            let (raw, rest) = input.split_at(len * 2);
            input = rest;
            units.clear();
            for pair in raw.chunks_exact(2) {
                let unit = u16::from_le_bytes([pair[0], pair[1]]);
                if unit == 0 {
                    return Err("文件路径含有空字符".into());
                }
                units.push(unit);
            }
            paths.push(path(&units)?);
        }
        if !input.is_empty() {
            return Err(INVALID.into());
        }
        Ok(Message::Selection { owner, paths })
    }

    pub(super) fn dispatch<P>(
        message: Message<P>,
        mut temporary_owner: impl FnMut() -> Result<[u8; 16], String>,
        receive: impl FnOnce(Vec<P>, Option<[u8; 16]>) -> Result<(), String>,
    ) -> Result<Option<[u8; 16]>, String> {
        match message {
            Message::Probe => temporary_owner().map(Some),
            Message::Selection { owner, paths } => {
                if let Some(expected) = owner
                    && temporary_owner()? != expected
                {
                    return Err("分享接收方已更换，请重新分享".into());
                }
                receive(paths, owner)?;
                Ok(None)
            }
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::ShareHost;
    use super::wire::{self, FRAME_LIMIT};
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

    /// Valid only for the owner generation that accepted the preflight.
    pub struct TemporarySharePermit {
        owner: [u8; 16],
        profile: Option<String>,
        host: ShareHost,
        started: bool,
    }

    #[derive(Clone)]
    pub struct HostLaunch<'a> {
        pub executable: &'a Path,
        pub data_dir: Option<&'a Path>,
        pub host: ShareHost,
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

    fn spawn_host(launch: &HostLaunch<'_>, action: &str) -> Result<(), String> {
        let mut command = std::process::Command::new(launch.executable);
        if let Some(dir) = launch.data_dir {
            command.arg("--data-dir").arg(dir);
        }
        command
            .args(launch.host.launch_args())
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
            self.serve_with_temporary_sources(
                || Err("接收方无法核对指定宿主".into()),
                || Err("接收方不支持临时分享来源".into()),
                |request, _, _| receive(request),
            )
        }

        /// Explicit targets require the current runtime before decoding paths.
        /// Return Err from temporary_owner unless it accepts temporary sources.
        /// Its identifier must change across restarts and node transitions.
        /// Recheck both the selected host and owner at worker adoption.
        pub fn serve_with_temporary_sources(
            &mut self,
            mut current_host: impl FnMut() -> Result<ShareHost, String>,
            mut temporary_owner: impl FnMut() -> Result<[u8; 16], String>,
            mut receive: impl FnMut(Request, Option<[u8; 16]>, ShareHost) -> Result<(), String>,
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
                let result = read_frame(handle, read_deadline).and_then(|bytes| {
                    let (host, body) = wire::check_target(&bytes, &mut current_host)?;
                    let message = wire::decode(body, decode_path)?;
                    wire::dispatch(message, &mut temporary_owner, |paths, owner| {
                        receive(Request { paths }, owner, host)
                    })
                });
                let response = match result {
                    Ok(Some(owner)) => json!({"temporary_owner":owner}),
                    Ok(None) => json!({"accepted":true}),
                    Err(e) => json!({"accepted":false,"error":e}),
                };
                let write_deadline = Instant::now() + SERVER_WRITE_WAIT;
                if write_frame(handle, response.to_string().as_bytes(), write_deadline).is_ok() {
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
                host: ShareHost::Default,
            }),
        )
    }

    pub fn submit_for_profile(
        request: &Request,
        profile: Option<&str>,
        launch: Option<HostLaunch<'_>>,
    ) -> Result<(), String> {
        submit_selection(request, profile, launch, None)
    }

    /// Probe before creating a temporary directory or reading any provider.
    pub fn preflight_temporary_sources(
        profile: Option<&str>,
        launch: Option<HostLaunch<'_>>,
    ) -> Result<TemporarySharePermit, String> {
        let (mut response, started) = exchange(wire::PROBE, profile, launch.as_ref())?;
        if let Some(error) = response["error"].as_str() {
            return Err(error.to_owned());
        }
        let value = response
            .get_mut("temporary_owner")
            .ok_or("接收方不支持临时分享来源")?;
        let owner = serde_json::from_value(value.take())
            .map_err(|_| "接收方不支持临时分享来源".to_owned())?;
        Ok(TemporarySharePermit {
            owner,
            profile: profile.map(str::to_owned),
            host: launch.map(|h| h.host).unwrap_or_default(),
            started,
        })
    }

    /// Submit the entire mixed selection and wait for the real handoff
    /// acknowledgement before releasing its temporary files.
    pub fn submit_temporary_for_profile(
        request: &Request,
        profile: Option<&str>,
        launch: Option<HostLaunch<'_>>,
        permit: TemporarySharePermit,
    ) -> Result<(), String> {
        if permit.profile.as_deref() != profile
            || launch.as_ref().map_or(&ShareHost::Default, |h| &h.host) != &permit.host
        {
            return Err("分享接收方已更换，请重新分享".into());
        }
        submit_selection(request, profile, launch, Some(permit))
    }

    fn submit_selection(
        request: &Request,
        profile: Option<&str>,
        launch: Option<HostLaunch<'_>>,
        permit: Option<TemporarySharePermit>,
    ) -> Result<(), String> {
        if request.paths.is_empty() {
            return Err("没有可分享的文件".into());
        }
        let payload = wire::encode(
            request.paths.iter().map(|p| p.as_os_str().encode_wide()),
            permit.as_ref().map(|p| p.owner),
        )?;
        let (response, started) = exchange(&payload, profile, launch.as_ref())?;
        super::finish_submission(
            response["accepted"] == true,
            response["error"].as_str(),
            || {
                if !started
                    && !permit.is_some_and(|p| p.started)
                    && let Some(host) = &launch
                {
                    spawn_host(host, "无法显示 MioCube")
                } else {
                    Ok(())
                }
            },
        )
    }

    fn exchange(
        payload: &[u8],
        profile: Option<&str>,
        launch: Option<&HostLaunch<'_>>,
    ) -> Result<(Value, bool), String> {
        let payload = wire::target(launch.map_or(&ShareHost::Default, |h| &h.host), payload)?;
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
        let response = serde_json::from_slice(&response).map_err(|e| e.to_string())?;
        Ok((response, started))
    }

    fn decode_path(units: &[u16]) -> Result<PathBuf, String> {
        let path = PathBuf::from(OsString::from_wide(units));
        if !path.is_absolute() {
            return Err("分享来源不是完整路径".into());
        }
        Ok(path)
    }

    #[test]
    fn windows_selection_rejects_a_relative_path_in_a_mixed_batch() {
        let paths = [r"C:\file", r"relative\file"];
        let bytes = wire::encode(paths.iter().map(|p| p.encode_utf16()), None).unwrap();
        assert!(wire::decode(&bytes, decode_path).is_err());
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

    fn read_frame(handle: HANDLE, deadline: Instant) -> Result<Vec<u8>, String> {
        let mut size = [0; 4];
        read_exact_deadline(handle, &mut size, deadline)?;
        let size = u32::from_le_bytes(size) as usize;
        if size == 0 || size > FRAME_LIMIT {
            return Err("分享选集过大".into());
        }
        let mut bytes = vec![0; size];
        read_exact_deadline(handle, &mut bytes, deadline)?;
        Ok(bytes)
    }

    fn write_frame(handle: HANDLE, data: &[u8], deadline: Instant) -> Result<(), String> {
        if data.is_empty() || data.len() > FRAME_LIMIT {
            return Err("分享选集过大".into());
        }
        write_all_deadline(handle, &(data.len() as u32).to_le_bytes(), deadline)?;
        write_all_deadline(handle, data, deadline)
    }
}

#[cfg(windows)]
pub use imp::*;

#[cfg(test)]
mod tests {
    use super::{ShareHost, finish_submission, pipe_name, wire};

    fn decode(bytes: &[u8]) -> Result<wire::Message<Vec<u16>>, String> {
        wire::decode(bytes, |path| Ok(path.to_vec()))
    }

    #[test]
    fn cold_and_warm_handoffs_require_the_same_host() {
        use ShareHost::*;

        let lab = Service("Lab".into());
        assert_eq!(lab.launch_args(), ["--service-name", "Lab"]);
        assert_eq!(Standalone.launch_args(), ["--standalone"]);
        assert!(Default.launch_args().is_empty());
        let selection = wire::encode(std::iter::once("file".encode_utf16()), None).unwrap();
        let temporary =
            wire::encode(std::iter::once("file".encode_utf16()), Some([7; 16])).unwrap();
        for body in [wire::PROBE.as_slice(), &selection, &temporary] {
            let default = wire::target(&Default, body).unwrap();
            assert_eq!(
                wire::check_target(&default, || panic!()).unwrap(),
                (Default, body)
            );
            let explicit = wire::target(&lab, body).unwrap();
            assert!(wire::check_target(&explicit, || Ok(Standalone)).is_err());
            assert!(wire::check_target(&explicit, || Ok(Service("Other".into()))).is_err());
            let (required, inner) =
                wire::check_target(&explicit, || Ok(Service("lab".into()))).unwrap();
            assert_eq!(required, lab);
            assert_eq!(inner, body);
            assert!(decode(inner).is_ok());
            let single = wire::target(&Standalone, body).unwrap();
            assert!(wire::check_target(&single, || Ok(lab.clone())).is_err());
            assert_eq!(
                wire::check_target(&single, || Ok(Standalone)).unwrap(),
                (Standalone, body)
            );
        }
        assert!(wire::target(&Service("".into()), wire::PROBE).is_err());
        assert!(wire::target(&lab, &vec![0; wire::FRAME_LIMIT]).is_err());
        assert!(wire::check_target(b"MCH1\x03La", || panic!()).is_err());
    }

    #[test]
    fn large_selection_and_unpaired_surrogates_round_trip() {
        let paths: Vec<_> = (0..3000)
            .map(|n| format!(r"C:\{}\{n:05}.txt", "d".repeat(105)))
            .collect();
        let bytes = wire::encode(paths.iter().map(|p| p.encode_utf16()), None).unwrap();
        assert_eq!(bytes.len(), 720_008);
        let wire::Message::Selection {
            paths: decoded,
            owner: None,
        } = decode(&bytes).unwrap()
        else {
            panic!("expected persistent selection");
        };
        assert_eq!(decoded.len(), paths.len());
        for (path, units) in paths.iter().zip(decoded) {
            assert!(path.encode_utf16().eq(units));
        }
        let path = [67, 58, 92, 0xd800];
        let bytes = wire::encode([path.into_iter()].into_iter(), None).unwrap();
        let wire::Message::Selection { paths, .. } = decode(&bytes).unwrap() else {
            panic!("expected raw UTF-16");
        };
        assert_eq!(paths[0], path);
    }

    #[test]
    fn selection_is_bounded_and_strictly_consumed() {
        let encode = |n| wire::encode(std::iter::once(std::iter::repeat_n(65, n)), None);
        let limit = (wire::FRAME_LIMIT - 12) / 2;
        assert_eq!(encode(limit).unwrap().len(), wire::FRAME_LIMIT);
        assert!(encode(limit + 1).is_err());
        assert!(wire::encode((0..4097).map(|_| std::iter::once(1)), None).is_err());
        let valid = encode(1).unwrap();
        for n in 0..valid.len() {
            assert!(decode(&valid[..n]).is_err());
        }
        for (offset, value) in [(4, 0), (4, 4097), (8, u32::MAX), (8, 0)] {
            let mut invalid = valid.clone();
            invalid[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            assert!(decode(&invalid).is_err());
        }
        let mut invalid = valid;
        invalid[12] = 0;
        assert!(decode(&invalid).is_err());
        invalid[12] = 65;
        invalid.push(0);
        assert!(decode(&invalid).is_err());
    }

    #[test]
    fn preflight_is_not_acceptance_and_a_changed_owner_cannot_receive() {
        let probe = || decode(wire::PROBE).unwrap();
        let denied = || Err("persistent only".to_owned());
        assert!(wire::dispatch(probe(), denied, |_, _| panic!()).is_err());
        let owner = || Ok([3; 16]);
        let permit = wire::dispatch(probe(), owner, |_, _| panic!()).unwrap();
        assert_eq!(permit, Some([3; 16]));
        let bytes = wire::encode((0..2).map(|_| std::iter::once(65)), permit).unwrap();
        let selection = || decode(&bytes).unwrap();
        assert!(wire::dispatch(selection(), denied, |_, _| panic!()).is_err());
        assert!(wire::dispatch(selection(), || Ok([4; 16]), |_, _| panic!()).is_err());
        let result = wire::dispatch(selection(), owner, |paths, generation| {
            assert_eq!(paths.len(), 2);
            assert_eq!(generation, permit);
            Err("not opened".into())
        });
        assert_eq!(result.unwrap_err(), "not opened");
        assert_eq!(wire::dispatch(selection(), owner, |_, _| Ok(())), Ok(None));
    }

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

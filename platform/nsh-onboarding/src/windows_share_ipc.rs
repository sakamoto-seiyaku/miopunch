//! Local handoff shared by the host and its Explorer COM command.

pub fn pipe_name(sid: &str, profile: Option<&str>) -> String {
    match profile {
        Some(profile) => format!(r"\\.\pipe\MioCube.Share.{sid}.{profile}"),
        None => format!(r"\\.\pipe\MioCube.Share.{sid}"),
    }
}

#[cfg(windows)]
mod imp {
    use serde_json::{Value, json};
    use std::{
        ffi::OsString,
        fs::File,
        io::{Read, Write},
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            io::{AsRawHandle, FromRawHandle},
        },
        path::{Path, PathBuf},
        time::{Duration, Instant},
    };
    use windows::{
        Win32::{
            Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree},
            Security::{
                Authorization::{
                    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                },
                GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
                TOKEN_USER, TokenUser,
            },
            Storage::FileSystem::{
                CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
                FILE_SHARE_NONE, FlushFileBuffers, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
            },
            System::{
                Pipes::{
                    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe,
                    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
                },
                Threading::{GetCurrentProcess, OpenProcessToken},
            },
        },
        core::{PCWSTR, PWSTR},
    };

    const FRAME_LIMIT: usize = 1024 * 1024;
    const HANDOFF_WAIT: Duration = Duration::from_secs(60);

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
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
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
                // SAFETY: a live server handle, with no overlapped operations.
                let connected = unsafe { ConnectNamedPipe(handle, None) };
                if let Err(error) = connected {
                    if error.code().0 as u32 != 0x80070217 {
                        // ERROR_PIPE_CONNECTED (535)
                        if error.code().0 as u32 == 0x800700E8 {
                            // client closed before accept
                            unsafe {
                                let _ = DisconnectNamedPipe(handle);
                            }
                            continue;
                        }
                        return Err(error.to_string());
                    }
                }
                let result = read_frame(&mut self.0)
                    .and_then(decode_request)
                    .and_then(&mut receive);
                let response = match result {
                    Ok(()) => json!({"accepted":true}),
                    Err(e) => json!({"accepted":false,"error":e}),
                };
                if write_frame(&mut self.0, &response).is_ok() {
                    // A disconnect discards unread pipe data. Complete this local
                    // ack read before releasing the connection.
                    unsafe {
                        let _ = FlushFileBuffers(handle);
                    }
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
        let mut file = loop {
            // SAFETY: valid nul-terminated pipe name; File owns the returned handle.
            match unsafe {
                CreateFileW(
                    PCWSTR(name.as_ptr()),
                    (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    Default::default(),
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
        write_frame(&mut file, &payload)?;
        let response = read_frame(&mut file)?;
        if response["accepted"] == true {
            if !started && let Some(host) = launch {
                // NSH's ordinary second-instance path restores a hidden window.
                // This launch deliberately skips WinRT share activation processing.
                spawn_host(host, "无法显示 MioCube")?;
            }
            Ok(())
        } else {
            Err(response["error"]
                .as_str()
                .unwrap_or("MioCube 未接管分享")
                .to_owned())
        }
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

    fn read_frame(file: &mut File) -> Result<Value, String> {
        let mut size = [0; 4];
        file.read_exact(&mut size)
            .map_err(|e| format!("分享交接读取失败：{e}"))?;
        let size = u32::from_le_bytes(size) as usize;
        if size == 0 || size > FRAME_LIMIT {
            return Err("分享选集过大".into());
        }
        let mut bytes = vec![0; size];
        file.read_exact(&mut bytes)
            .map_err(|e| format!("分享交接读取失败：{e}"))?;
        serde_json::from_slice(&bytes).map_err(|e| e.to_string())
    }

    fn write_frame(file: &mut File, value: &Value) -> Result<(), String> {
        let data = serde_json::to_vec(value).map_err(|e| e.to_string())?;
        if data.len() > FRAME_LIMIT {
            return Err("分享选集过大".into());
        }
        file.write_all(&(data.len() as u32).to_le_bytes())
            .map_err(|e| format!("分享交接写入失败：{e}"))?;
        file.write_all(&data)
            .map_err(|e| format!("分享交接写入失败：{e}"))
    }
}

#[cfg(windows)]
pub use imp::*;

#[cfg(test)]
mod tests {
    use super::pipe_name;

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

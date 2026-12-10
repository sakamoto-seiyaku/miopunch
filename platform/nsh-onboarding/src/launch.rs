use std::{
    ffi::OsString,
    path::{Component, Path, PathBuf},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProfileDir {
    pub path: PathBuf,
    pub name: String,
}

impl ProfileDir {
    pub fn parse(path: PathBuf) -> Result<Self, String> {
        let name = validate_data_dir(&path)?;
        Ok(Self { path, name })
    }

    /// Parses a machine-level `--data-dir` path for Windows service / agent /
    /// installer modes, permitting spaces in directory names (e.g.
    /// `C:\Program Data\MioCube`).
    pub fn parse_service_data_dir(path: PathBuf) -> Result<Self, String> {
        let name = validate_service_data_dir(&path)?;
        Ok(Self { path, name })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LaunchMode {
    #[default]
    Default,
    Standalone,
    Tray,
    Service,
    DesktopAgent,
    InstallService,
    UninstallService,
}

impl LaunchMode {
    pub const fn is_ui_mode(self) -> bool {
        matches!(self, Self::Default | Self::Standalone | Self::Tray)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LaunchConfig {
    pub mode: LaunchMode,
    pub service_name: Option<String>,
    pub profile: Option<ProfileDir>,
    pub host_only: bool,
    pub share_paths: Vec<PathBuf>,
}

impl LaunchConfig {
    pub fn parse<I, S>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
        let mut config = Self::default();
        let mut index = 0;
        let mut collecting_share = false;
        let mut saw_share = false;
        let mut explicit_mode = false;
        let mut raw_data_dir: Option<PathBuf> = None;

        let set_mode = |config: &mut Self, explicit: &mut bool, next: LaunchMode| -> Result<(), String> {
            if *explicit {
                return Err("不能同时指定多个运行模式参数".into());
            }
            config.mode = next;
            *explicit = true;
            Ok(())
        };

        while index < args.len() {
            let arg = &args[index];
            if arg == "--standalone" {
                collecting_share = false;
                set_mode(&mut config, &mut explicit_mode, LaunchMode::Standalone)?;
                index += 1;
                continue;
            }
            if arg == "--tray" {
                collecting_share = false;
                set_mode(&mut config, &mut explicit_mode, LaunchMode::Tray)?;
                index += 1;
                continue;
            }
            if arg == "--service" {
                collecting_share = false;
                set_mode(&mut config, &mut explicit_mode, LaunchMode::Service)?;
                index += 1;
                continue;
            }
            if arg == "--desktop-agent" {
                collecting_share = false;
                set_mode(&mut config, &mut explicit_mode, LaunchMode::DesktopAgent)?;
                index += 1;
                continue;
            }
            if arg == "--install-service" {
                collecting_share = false;
                set_mode(&mut config, &mut explicit_mode, LaunchMode::InstallService)?;
                index += 1;
                continue;
            }
            if arg == "--uninstall-service" {
                collecting_share = false;
                set_mode(&mut config, &mut explicit_mode, LaunchMode::UninstallService)?;
                index += 1;
                continue;
            }
            if arg == "--service-name" {
                collecting_share = false;
                let Some(raw) = args.get(index + 1) else {
                    return Err("缺少 --service-name 服务名称参数".into());
                };
                if config.service_name.is_some() {
                    return Err("重复指定了 --service-name".into());
                }
                let Some(name) = raw.to_str() else {
                    return Err("服务名称必须是有效的 ASCII 字符".into());
                };
                miocube_types::host_ipc::validate_service_name(name)
                    .map_err(|err| format!("无效的 --service-name：{err}"))?;
                config.service_name = Some(name.to_owned());
                index += 2;
                continue;
            }
            if arg == "--data-dir" {
                collecting_share = false;
                let Some(raw) = args.get(index + 1) else {
                    return Err("缺少 --data-dir 路径参数".into());
                };
                if raw_data_dir.is_some() {
                    return Err("重复指定了 --data-dir".into());
                }
                raw_data_dir = Some(PathBuf::from(raw));
                index += 2;
                continue;
            }
            if arg == "--share-host" {
                collecting_share = false;
                config.host_only = true;
                index += 1;
                continue;
            }
            if arg == "--share" {
                collecting_share = true;
                saw_share = true;
                index += 1;
                continue;
            }
            if collecting_share {
                config.share_paths.push(PathBuf::from(arg));
            }
            index += 1;
        }
        if let Some(path) = raw_data_dir {
            let profile = if config.mode.is_ui_mode() {
                ProfileDir::parse(path)?
            } else {
                ProfileDir::parse_service_data_dir(path)?
            };
            config.profile = Some(profile);
        }
        if saw_share && config.share_paths.is_empty() {
            return Err("缺少要分享的文件或文件夹路径".into());
        }
        if config.host_only && saw_share {
            return Err("--share-host 不能与 --share 同时使用".into());
        }
        if !config.mode.is_ui_mode() && (saw_share || config.host_only) {
            return Err("后台服务或安装模式不能与 --share / --share-host 同时使用".into());
        }
        if config.mode == LaunchMode::Standalone && config.service_name.is_some() {
            return Err("--standalone 不能与 --service-name 同时使用".into());
        }
        Ok(config)
    }

    pub fn profile_name(&self) -> Option<&str> {
        self.profile.as_ref().map(|profile| profile.name.as_str())
    }

    pub fn is_share_activation(&self) -> bool {
        self.host_only || !self.share_paths.is_empty()
    }

    /// Resolves the Windows Host service configuration from this launch config.
    #[cfg(feature = "host-runtime")]
    pub fn to_service_config(
        &self,
    ) -> Result<miopunch_native_probe::windows_service::ServiceConfig, String> {
        miopunch_native_probe::windows_service::ServiceConfig::new(
            self.service_name.clone(),
            self.profile.as_ref().map(|profile| profile.path.clone()),
        )
    }
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
pub fn file_action_error(error: &str) -> String {
    let message = if error.contains("NO_INTERACTIVE_COMPANION") {
        "文件传输尚未就绪。请在当前 Windows 登录会话中打开 MioCube，然后重试。"
    } else if error.contains("FILE_DATA_STORAGE_UNAVAILABLE")
        || error.contains("用户端文件数据面将在后续版本提供")
    {
        "当前后台服务尚不支持此文件操作。"
    } else {
        error
    };
    crate::sanitize_diagnostic_text(message)
}

pub fn validate_data_dir(path: &Path) -> Result<String, String> {
    if !path.is_absolute() {
        return Err("数据目录必须使用绝对路径".into());
    }
    let Some(basename) = path.file_name().and_then(|name| name.to_str()) else {
        return Err("数据目录缺少有效的配置名".into());
    };
    if basename.is_empty()
        || !basename
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err("数据目录名称只能包含 ASCII 字母、数字或连字符".into());
    }
    Ok(profile_key_for_path(path, basename, cfg!(windows)))
}

pub fn validate_service_data_dir(path: &Path) -> Result<String, String> {
    if !path.is_absolute() {
        return Err("数据目录必须使用绝对路径".into());
    }
    let Some(basename) = path.file_name().and_then(|name| name.to_str()) else {
        return Err("数据目录缺少有效的目录名".into());
    };
    if basename.trim().is_empty()
        || path
            .to_string_lossy()
            .chars()
            .any(|ch| ch.is_control() || ch == '"')
    {
        return Err("服务数据目录包含无效字符".into());
    }
    let sanitized = miocube_types::host_ipc::sanitize_pipe_component(basename);
    Ok(profile_key_for_path(path, &sanitized, cfg!(windows)))
}

pub(crate) fn profile_key_for_path(path: &Path, basename: &str, case_fold: bool) -> String {
    let normalized = normalize_profile_path(path, case_fold);
    let digest = sha256(normalized.as_bytes());
    let mut short_hash = String::with_capacity(12);
    for byte in &digest[..6] {
        use std::fmt::Write as _;
        let _ = write!(&mut short_hash, "{byte:02x}");
    }
    format!("{basename}-{short_hash}")
}

fn normalize_profile_path(path: &Path, case_fold: bool) -> String {
    let mut prefix: Option<String> = None;
    let mut has_root = false;
    let mut segments: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(p) => {
                let raw = p.as_os_str().to_string_lossy().replace('\\', "/");
                let cleaned = raw.strip_prefix("//?/").unwrap_or(&raw).to_owned();
                prefix = Some(cleaned);
            }
            Component::RootDir => {
                has_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                segments.pop();
            }
            Component::Normal(part) => {
                segments.push(part.to_string_lossy().into_owned());
            }
        }
    }
    let mut normalized = String::new();
    if let Some(p) = prefix {
        normalized.push_str(&p);
    }
    if has_root {
        normalized.push('/');
    }
    normalized.push_str(&segments.join("/"));
    if case_fold {
        normalized.to_lowercase()
    } else {
        normalized
    }
}

/// Pure-Rust FIPS 180-4 SHA-256 digest (avoids adding workspace dependencies).
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for block in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut out = [0u8; 32];
    for (chunk, word) in out.chunks_exact_mut(4).zip(h) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows_share_ipc::pipe_name;

    #[test]
    fn parses_default_host_and_url_scheme_launches() {
        let default = LaunchConfig::parse(Vec::<&str>::new()).unwrap();
        assert_eq!(default, LaunchConfig::default());
        assert_eq!(
            pipe_name("S-1-5-21-100", default.profile_name()),
            r"\\.\pipe\MioCube.Share.S-1-5-21-100"
        );

        let host_only = LaunchConfig::parse(["--share-host"]).unwrap();
        assert!(host_only.host_only);
        assert!(host_only.profile.is_none());

        // URL scheme activations pass a positional URI and must keep default profile launch intact.
        let url_launch = LaunchConfig::parse(["miocube-onboarding://invite/abc"]).unwrap();
        assert_eq!(url_launch, LaunchConfig::default());
    }

    #[test]
    fn parses_profile_scoped_host_and_share_handoff() {
        let dir = if cfg!(windows) {
            r"C:\Users\tester\miocube-link-1130-a"
        } else {
            "/tmp/miocube-link-1130-a"
        };
        let expected_name = validate_data_dir(Path::new(dir)).unwrap();
        assert!(expected_name.starts_with("miocube-link-1130-a-"));
        assert!(
            expected_name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        );
        let host = LaunchConfig::parse(["--data-dir", dir]).unwrap();
        assert_eq!(
            host.profile,
            Some(ProfileDir {
                path: PathBuf::from(dir),
                name: expected_name.clone(),
            })
        );
        assert!(!host.host_only);
        assert!(host.share_paths.is_empty());
        assert_eq!(
            pipe_name("S-1-5-21-100", host.profile_name()),
            format!(r"\\.\pipe\MioCube.Share.S-1-5-21-100.{expected_name}")
        );

        let share = LaunchConfig::parse([
            "--data-dir",
            dir,
            "--share",
            "/tmp/a.txt",
            "/tmp/dir-with-empty",
        ])
        .unwrap();
        assert_eq!(share.profile_name(), Some(expected_name.as_str()));
        assert_eq!(
            share.share_paths,
            vec![PathBuf::from("/tmp/a.txt"), PathBuf::from("/tmp/dir-with-empty")]
        );

        let wake = LaunchConfig::parse(["--data-dir", dir, "--share-host"]).unwrap();
        assert_eq!(wake.profile_name(), Some(expected_name.as_str()));
        assert!(wake.host_only);
    }

    #[test]
    fn rejects_invalid_profile_and_empty_share_arguments() {
        assert!(LaunchConfig::parse(["--data-dir"]).is_err());
        assert!(LaunchConfig::parse(["--data-dir", "relative-dir"]).is_err());
        let bad_profile = if cfg!(windows) {
            r"C:\Users\tester\bad_profile!"
        } else {
            "/tmp/bad_profile!"
        };
        assert!(LaunchConfig::parse(["--data-dir", bad_profile]).is_err());
        assert!(LaunchConfig::parse(["--share"]).is_err());
        assert!(LaunchConfig::parse(["--share-host", "--share", "/tmp/a.txt"]).is_err());
    }

    #[test]
    #[cfg(feature = "host-runtime")]
    fn parses_all_windows_service_and_companion_modes() {
        let dir = if cfg!(windows) {
            r"C:\ProgramData\MioCube"
        } else {
            "/tmp/miocube-svc"
        };

        let standalone = LaunchConfig::parse(["--standalone"]).unwrap();
        assert_eq!(standalone.mode, LaunchMode::Standalone);
        assert!(standalone.mode.is_ui_mode());

        let tray = LaunchConfig::parse(["--tray", "--service-name", "MioCubeE2E_1"]).unwrap();
        assert_eq!(tray.mode, LaunchMode::Tray);
        assert_eq!(tray.service_name.as_deref(), Some("MioCubeE2E_1"));
        assert!(tray.mode.is_ui_mode());

        let service =
            LaunchConfig::parse(["--service", "--service-name", "MioCube-Test", "--data-dir", dir])
                .unwrap();
        assert_eq!(service.mode, LaunchMode::Service);
        assert!(!service.mode.is_ui_mode());
        let svc_cfg = service.to_service_config().unwrap();
        assert_eq!(svc_cfg.service_name, "MioCube-Test");
        assert_eq!(svc_cfg.data_dir, PathBuf::from(dir));
        assert!(svc_cfg.is_custom_service_name());

        let agent = LaunchConfig::parse(["--desktop-agent", "--data-dir", dir]).unwrap();
        assert_eq!(agent.mode, LaunchMode::DesktopAgent);
        let agent_cfg = agent.to_service_config().unwrap();
        assert!(!agent_cfg.is_custom_service_name());
        assert_eq!(agent_cfg.data_dir, PathBuf::from(dir));

        let install = LaunchConfig::parse(["--install-service"]).unwrap();
        assert_eq!(install.mode, LaunchMode::InstallService);

        let uninstall =
            LaunchConfig::parse(["--uninstall-service", "--service-name", "MioCubeTest"]).unwrap();
        assert_eq!(uninstall.mode, LaunchMode::UninstallService);
        assert_eq!(uninstall.service_name.as_deref(), Some("MioCubeTest"));
    }

    #[test]
    #[cfg(feature = "host-runtime")]
    fn allows_spaced_data_dir_in_service_modes_while_keeping_ui_profiles_strict() {
        let spaced_dir = if cfg!(windows) {
            r"C:\Program Data\MioCube Host Service"
        } else {
            "/tmp/MioCube Host Service"
        };

        // Flag order independent: --data-dir before or after --service both work.
        let before = LaunchConfig::parse(["--data-dir", spaced_dir, "--service"]).unwrap();
        assert_eq!(before.mode, LaunchMode::Service);
        assert_eq!(
            before.to_service_config().unwrap().data_dir,
            PathBuf::from(spaced_dir)
        );

        let after = LaunchConfig::parse(["--desktop-agent", "--data-dir", spaced_dir]).unwrap();
        assert_eq!(after.mode, LaunchMode::DesktopAgent);
        assert_eq!(
            after.to_service_config().unwrap().data_dir,
            PathBuf::from(spaced_dir)
        );

        let install = LaunchConfig::parse(["--install-service", "--data-dir", spaced_dir]).unwrap();
        assert_eq!(install.mode, LaunchMode::InstallService);
        assert_eq!(
            install.to_service_config().unwrap().data_dir,
            PathBuf::from(spaced_dir)
        );

        // Legacy UI modes keep strict profile basename validation (spaces rejected).
        assert!(LaunchConfig::parse(["--data-dir", spaced_dir]).is_err());
        assert!(LaunchConfig::parse(["--standalone", "--data-dir", spaced_dir]).is_err());
        // Service modes still reject relative paths.
        assert!(LaunchConfig::parse(["--service", "--data-dir", "relative dir"]).is_err());
    }

    #[test]
    fn rejects_conflicting_modes_and_invalid_service_name_flags() {
        assert!(LaunchConfig::parse(["--service", "--tray"]).is_err());
        assert!(LaunchConfig::parse(["--standalone", "--desktop-agent"]).is_err());
        assert!(LaunchConfig::parse(["--install-service", "--uninstall-service"]).is_err());
        assert!(LaunchConfig::parse(["--service", "--service"]).is_err());
        assert!(LaunchConfig::parse(["--service", "--share", "/tmp/a.txt"]).is_err());
        assert!(LaunchConfig::parse(["--install-service", "--share-host"]).is_err());
        assert!(LaunchConfig::parse(["--standalone", "--service-name", "CustomSvc"]).is_err());
        assert!(LaunchConfig::parse(["--service-name"]).is_err());
        assert!(LaunchConfig::parse(["--service-name", "bad name"]).is_err());
        assert!(LaunchConfig::parse(["--service-name", "-invalid"]).is_err());
        assert!(LaunchConfig::parse(["--service-name", "A", "--service-name", "B"]).is_err());
    }
}

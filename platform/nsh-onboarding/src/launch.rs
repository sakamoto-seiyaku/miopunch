use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

#[cfg(feature = "host-runtime")]
use miocube_native::windows_service::config::install_plan::{InstallOperation, InstallScope};
use miocube_types::profile_key::profile_key_for_path;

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
    RepairService,
    UninstallService,
    InstallUser,
    RepairUser,
    UninstallUser,
    ElevatedControl,
}

impl LaunchMode {
    #[cfg(feature = "host-runtime")]
    pub fn installation(self) -> Option<(InstallOperation, InstallScope)> {
        use InstallOperation::*;
        use InstallScope::*;
        match self {
            Self::InstallService => Some((Install, Machine)),
            Self::RepairService => Some((Repair, Machine)),
            Self::UninstallService => Some((Uninstall, Machine)),
            Self::InstallUser => Some((Install, User)),
            Self::RepairUser => Some((Repair, User)),
            Self::UninstallUser => Some((Uninstall, User)),
            Self::Default
            | Self::Standalone
            | Self::Tray
            | Self::Service
            | Self::DesktopAgent
            | Self::ElevatedControl => None,
        }
    }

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
    pub elevated_control_token: Option<String>,
    pub elevated_parent_pid: Option<u32>,
    pub elevated_parent_ctime: Option<u64>,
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

        let set_mode =
            |config: &mut Self, explicit: &mut bool, next: LaunchMode| -> Result<(), String> {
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
            if arg == "--elevated-control" {
                collecting_share = false;
                let Some(raw) = args.get(index + 1) else {
                    return Err("缺少 --elevated-control 令牌参数".into());
                };
                let Some(token) = raw.to_str() else {
                    return Err("无效的 --elevated-control 令牌".into());
                };
                if token.len() != 32
                    || !token
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                {
                    return Err("无效的 --elevated-control 令牌".into());
                }
                set_mode(&mut config, &mut explicit_mode, LaunchMode::ElevatedControl)?;
                config.elevated_control_token = Some(token.to_owned());
                index += 2;
                continue;
            }
            if arg == "--parent-pid" {
                collecting_share = false;
                let Some(raw) = args.get(index + 1).and_then(|value| value.to_str()) else {
                    return Err("缺少有效的 --parent-pid 参数".into());
                };
                if config.elevated_parent_pid.is_some() {
                    return Err("重复指定了 --parent-pid".into());
                }
                let pid: u32 = raw
                    .parse()
                    .map_err(|_| "无效的 --parent-pid 参数".to_owned())?;
                if pid == 0 {
                    return Err("无效的 --parent-pid 参数".into());
                }
                config.elevated_parent_pid = Some(pid);
                index += 2;
                continue;
            }
            if arg == "--parent-ctime" {
                collecting_share = false;
                let Some(raw) = args.get(index + 1).and_then(|value| value.to_str()) else {
                    return Err("缺少有效的 --parent-ctime 参数".into());
                };
                if config.elevated_parent_ctime.is_some() {
                    return Err("重复指定了 --parent-ctime".into());
                }
                let ctime: u64 = raw
                    .parse()
                    .map_err(|_| "无效的 --parent-ctime 参数".to_owned())?;
                if ctime == 0 {
                    return Err("无效的 --parent-ctime 参数".into());
                }
                config.elevated_parent_ctime = Some(ctime);
                index += 2;
                continue;
            }
            let setup = match arg.to_str() {
                Some("--install-service") => Some(LaunchMode::InstallService),
                Some("--repair-service") => Some(LaunchMode::RepairService),
                Some("--uninstall-service") => Some(LaunchMode::UninstallService),
                Some("--install-user") => Some(LaunchMode::InstallUser),
                Some("--repair-user") => Some(LaunchMode::RepairUser),
                Some("--uninstall-user") => Some(LaunchMode::UninstallUser),
                _ => None,
            };
            if let Some(mode) = setup {
                collecting_share = false;
                set_mode(&mut config, &mut explicit_mode, mode)?;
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
        if matches!(
            config.mode,
            LaunchMode::InstallUser | LaunchMode::RepairUser | LaunchMode::UninstallUser
        ) && (config.service_name.is_some() || raw_data_dir.is_some())
        {
            return Err("用户外壳注册不接受 --service-name 或 --data-dir".into());
        }
        if config.mode == LaunchMode::ElevatedControl {
            if raw_data_dir.is_some() {
                return Err("--elevated-control 不接受 --data-dir".into());
            }
            if config.elevated_parent_pid.is_none() || config.elevated_parent_ctime.is_none() {
                return Err(
                    "--elevated-control 必须同时指定 --parent-pid 与 --parent-ctime".into(),
                );
            }
        } else if config.elevated_parent_pid.is_some() || config.elevated_parent_ctime.is_some() {
            return Err(
                "--parent-pid 与 --parent-ctime 仅允许与 --elevated-control 同时使用".into(),
            );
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

    /// Keep an explicit service distinct from default discovery, even when
    /// the requested name happens to be the default service's name.
    #[cfg(any(test, all(windows, feature = "host-runtime")))]
    pub fn share_host(&self) -> crate::windows_share_ipc::ShareHost {
        use crate::windows_share_ipc::ShareHost;
        match (&self.mode, &self.service_name) {
            (LaunchMode::Standalone, _) => ShareHost::Standalone,
            (_, Some(name)) => ShareHost::Service(name.clone()),
            _ => ShareHost::Default,
        }
    }

    /// Resolves the Windows Host service configuration from this launch config.
    #[cfg(feature = "host-runtime")]
    pub fn to_service_config(
        &self,
    ) -> Result<miocube_native::windows_service::ServiceConfig, String> {
        miocube_native::windows_service::ServiceConfig::new(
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
    fn share_target_survives_cold_launch_and_checks_warm_owner() {
        use crate::windows_share_ipc::ShareHost::{Default, Service, Standalone};

        for (args, expected) in [
            (vec![], Default),
            (vec!["--standalone"], Standalone),
            (vec!["--service-name", "Lab"], Service("Lab".into())),
        ] {
            for suffix in [vec![], vec!["--share-host"], vec!["--share", "a.txt"]] {
                let launch = LaunchConfig::parse(args.iter().copied().chain(suffix)).unwrap();
                let target = launch.share_host();
                assert_eq!(target, expected);
                assert_eq!(
                    target.check(&Standalone).is_ok(),
                    expected != Service("Lab".into())
                );
                assert_eq!(
                    target.check(&Service("lab".into())).is_ok(),
                    expected != Standalone
                );
                assert_eq!(
                    target.check(&Service("Other".into())).is_ok(),
                    expected == Default
                );
            }
        }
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
            vec![
                PathBuf::from("/tmp/a.txt"),
                PathBuf::from("/tmp/dir-with-empty")
            ]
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

        let service = LaunchConfig::parse([
            "--service",
            "--service-name",
            "MioCube-Test",
            "--data-dir",
            dir,
        ])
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
    fn elevated_control_mode_parses_strict_hex_token_only() {
        let token = "0123456789abcdef0123456789abcdef";
        let cfg = LaunchConfig::parse([
            "--elevated-control",
            token,
            "--service-name",
            "MioCubeHostService",
            "--parent-pid",
            "4242",
            "--parent-ctime",
            "13370001",
        ])
        .unwrap();
        assert_eq!(cfg.mode, LaunchMode::ElevatedControl);
        assert!(!cfg.mode.is_ui_mode());
        assert_eq!(cfg.elevated_control_token.as_deref(), Some(token));
        assert_eq!(cfg.elevated_parent_pid, Some(4242));
        assert_eq!(cfg.elevated_parent_ctime, Some(13370001));
        assert_eq!(cfg.service_name.as_deref(), Some("MioCubeHostService"));

        assert!(LaunchConfig::parse(["--elevated-control"]).is_err());
        assert!(LaunchConfig::parse(["--elevated-control", "not-hex"]).is_err());
        assert!(LaunchConfig::parse(["--elevated-control", token]).is_err());
        assert!(
            LaunchConfig::parse([
                "--elevated-control",
                token,
                "--parent-pid",
                "0",
                "--parent-ctime",
                "1",
            ])
            .is_err()
        );
        assert!(LaunchConfig::parse(["--parent-pid", "42", "--parent-ctime", "1"]).is_err());
        assert!(
            LaunchConfig::parse([
                "--elevated-control",
                token,
                "--parent-pid",
                "42",
                "--parent-ctime",
                "1",
                "--data-dir",
                "/tmp/a",
            ])
            .is_err()
        );
        assert!(
            LaunchConfig::parse([
                "--elevated-control",
                token,
                "--parent-pid",
                "42",
                "--parent-ctime",
                "1",
                "--service",
            ])
            .is_err()
        );
    }

    #[test]
    #[cfg(feature = "host-runtime")]
    fn setup_modes_select_only_the_requested_scope() {
        use InstallOperation::*;
        use InstallScope::*;
        for (flag, operation, scope) in [
            ("--install-service", Install, Machine),
            ("--repair-service", Repair, Machine),
            ("--uninstall-service", Uninstall, Machine),
            ("--install-user", Install, User),
            ("--repair-user", Repair, User),
            ("--uninstall-user", Uninstall, User),
        ] {
            let launch = LaunchConfig::parse([flag]).unwrap();
            assert!(!launch.mode.is_ui_mode());
            assert_eq!(launch.mode.installation(), Some((operation, scope)));
            assert!(LaunchConfig::parse([flag, "--share-host"]).is_err());
            assert!(LaunchConfig::parse([flag, "--repair-service"]).is_err());
        }
        assert!(LaunchConfig::parse(["--install-user", "--service-name", "Custom"]).is_err());
        let repair = LaunchConfig::parse(["--repair-service", "--service-name", "Custom"]).unwrap();
        assert_eq!(repair.to_service_config().unwrap().service_name, "Custom");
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

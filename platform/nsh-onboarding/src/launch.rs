use std::{
    ffi::OsString,
    path::{Path, PathBuf},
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
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LaunchConfig {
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
        while index < args.len() {
            let arg = &args[index];
            if arg == "--data-dir" {
                collecting_share = false;
                let Some(raw) = args.get(index + 1) else {
                    return Err("缺少 --data-dir 路径参数".into());
                };
                if config.profile.is_some() {
                    return Err("重复指定了 --data-dir".into());
                }
                config.profile = Some(ProfileDir::parse(PathBuf::from(raw))?);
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
        if saw_share && config.share_paths.is_empty() {
            return Err("缺少要分享的文件或文件夹路径".into());
        }
        if config.host_only && saw_share {
            return Err("--share-host 不能与 --share 同时使用".into());
        }
        Ok(config)
    }

    pub fn profile_name(&self) -> Option<&str> {
        self.profile.as_ref().map(|profile| profile.name.as_str())
    }
}

pub fn validate_data_dir(path: &Path) -> Result<String, String> {
    if !path.is_absolute() {
        return Err("数据目录必须使用绝对路径".into());
    }
    let Some(profile) = path.file_name().and_then(|name| name.to_str()) else {
        return Err("数据目录缺少有效的配置名".into());
    };
    if profile.is_empty()
        || !profile
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err("数据目录名称只能包含 ASCII 字母、数字或连字符".into());
    }
    Ok(profile.to_owned())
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
        let host = LaunchConfig::parse(["--data-dir", dir]).unwrap();
        assert_eq!(
            host.profile,
            Some(ProfileDir {
                path: PathBuf::from(dir),
                name: "miocube-link-1130-a".into(),
            })
        );
        assert!(!host.host_only);
        assert!(host.share_paths.is_empty());
        assert_eq!(
            pipe_name("S-1-5-21-100", host.profile_name()),
            r"\\.\pipe\MioCube.Share.S-1-5-21-100.miocube-link-1130-a"
        );

        let share = LaunchConfig::parse([
            "--data-dir",
            dir,
            "--share",
            "/tmp/a.txt",
            "/tmp/dir-with-empty",
        ])
        .unwrap();
        assert_eq!(share.profile_name(), Some("miocube-link-1130-a"));
        assert_eq!(
            share.share_paths,
            vec![PathBuf::from("/tmp/a.txt"), PathBuf::from("/tmp/dir-with-empty")]
        );

        let wake = LaunchConfig::parse(["--data-dir", dir, "--share-host"]).unwrap();
        assert_eq!(wake.profile_name(), Some("miocube-link-1130-a"));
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
}

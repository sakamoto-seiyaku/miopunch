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
}

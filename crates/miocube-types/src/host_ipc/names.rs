pub const DEFAULT_SERVICE_NAME: &str = "MioCubeHostService";
pub const MAX_SERVICE_NAME_LEN: usize = 64;

pub fn validate_service_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("service name must not be empty".to_owned());
    }
    if name.len() > MAX_SERVICE_NAME_LEN {
        return Err(format!(
            "service name exceeds {MAX_SERVICE_NAME_LEN} characters"
        ));
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err("service name must start with an ASCII letter or digit".to_owned());
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(
            "service name may only contain ASCII letters, digits, '-', '_', or '.'".to_owned(),
        );
    }
    Ok(())
}

/// Sanitizes an arbitrary service name into a deterministic Named Pipe suffix.
pub fn sanitize_pipe_component(service_name: &str) -> String {
    let sanitized: String = service_name
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
                byte as char
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        DEFAULT_SERVICE_NAME.to_owned()
    } else {
        sanitized
    }
}

pub fn default_socket_path(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join("localapi.sock")
}

/// Parse and canonicalize the persisted SID spelling. Only the host can
/// authenticate a token; this function checks the text representation.
pub fn operator_sid(value: &str) -> Result<String, &'static str> {
    let invalid_sid = || "operator must be a Windows SID";
    let fields = value
        .strip_prefix("S-")
        .or_else(|| value.strip_prefix("s-"))
        .ok_or_else(invalid_sid)?;
    let mut fields = fields.split('-');
    if fields.next() != Some("1") {
        return Err(invalid_sid());
    }
    let authority = fields.next().ok_or_else(invalid_sid)?;
    let authority = if let Some(hex) = authority
        .strip_prefix("0x")
        .or_else(|| authority.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16)
    } else {
        authority.parse::<u64>()
    }
    .map_err(|_| invalid_sid())?;
    if authority >= 1u64 << 48 {
        return Err(invalid_sid());
    }
    let mut sid = if authority > u64::from(u32::MAX) {
        format!("S-1-0x{authority:012x}")
    } else {
        format!("S-1-{authority}")
    };
    let mut count = 0;
    for field in fields {
        if field.is_empty() || !field.bytes().all(|b| b.is_ascii_digit()) || count == 15 {
            return Err(invalid_sid());
        }
        let sub = field.parse::<u32>().map_err(|_| invalid_sid())?;
        use std::fmt::Write as _;
        write!(sid, "-{sub}").expect("write to string");
        count += 1;
    }
    if count == 0 {
        return Err(invalid_sid());
    }
    Ok(sid)
}

const PIPE_PREFIX: &str = r"\\.\pipe\";
const CLI_PREFIX: &str = "MioCube.Cli.";

pub enum ServicePipe {
    Agent,
    User,
    Cli,
}

impl ServicePipe {
    /// Format an already validated service configuration.
    pub fn path(self, service: &str) -> String {
        let prefix = match self {
            Self::Agent => "MioCube.Agent.",
            Self::User => "MioCube.User.",
            Self::Cli => CLI_PREFIX,
        };
        format!("{PIPE_PREFIX}{prefix}{}", sanitize_pipe_component(service))
    }
}

/// The target determines which OS identity the client must verify.
#[derive(Debug, Eq, PartialEq)]
pub enum CliPipeTarget {
    Managed { path: String, service: String },
    Standalone { path: String },
}

impl CliPipeTarget {
    pub fn resolve(pipe: Option<&str>, service: Option<&str>) -> Result<Self, String> {
        let Some(pipe) = pipe else {
            let service = service.unwrap_or(DEFAULT_SERVICE_NAME);
            validate_service_name(service)?;
            return Ok(Self::Managed {
                path: ServicePipe::Cli.path(service),
                service: service.to_owned(),
            });
        };
        let name = strip_prefix(pipe, PIPE_PREFIX).unwrap_or(pipe);
        let path = Self::local_path(name)?;
        let inferred = strip_prefix(name, CLI_PREFIX)
            .filter(|suffix| strip_prefix(suffix, "User.S-1-").is_none());
        if let Some(suffix) = inferred {
            validate_service_name(suffix)?;
        }
        if let Some(service) = service {
            validate_service_name(service)?;
        }
        match service.or(inferred) {
            Some(service) => Ok(Self::Managed {
                path,
                service: service.to_owned(),
            }),
            None => Ok(Self::Standalone { path }),
        }
    }

    fn local_path(name: &str) -> Result<String, String> {
        if name.is_empty()
            || matches!(name, "." | "..")
            || name.contains(['\\', '/', '\0'])
            || name.chars().any(char::is_control)
            || PIPE_PREFIX.len() + name.encode_utf16().count() > 256
        {
            return Err("--pipe must be a local named pipe".to_owned());
        }
        Ok(format!("{PIPE_PREFIX}{name}"))
    }

    pub fn profile_path(sid: &str, profile: &str) -> Result<String, String> {
        Self::local_path(&format!("{CLI_PREFIX}User.{sid}.{profile}"))
    }
}

fn strip_prefix<'a>(name: &'a str, prefix: &str) -> Option<&'a str> {
    name.get(..prefix.len())
        .filter(|part| part.eq_ignore_ascii_case(prefix))
        .map(|_| &name[prefix.len()..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_sanitizes_service_names() {
        assert!(validate_service_name("MioCubeHostService").is_ok());
        assert!(validate_service_name("MioCube-Test_1.2").is_ok());
        assert!(validate_service_name("").is_err());
        assert!(validate_service_name("-leading-dash").is_err());
        assert!(validate_service_name("bad name").is_err());
        assert!(validate_service_name(r"bad\slash").is_err());
        assert!(validate_service_name("bad/slash").is_err());
        assert!(validate_service_name(&"a".repeat(MAX_SERVICE_NAME_LEN + 1)).is_err());

        assert_eq!(sanitize_pipe_component("MioCube Test/1"), "MioCube_Test_1");
        assert_eq!(sanitize_pipe_component(""), DEFAULT_SERVICE_NAME);
    }

    #[test]
    fn cli_rejects_bad_targets_before_opening_a_pipe() {
        for name in ["", "-leading", "bad name", "bad/suffix", "bad\0suffix"] {
            assert!(CliPipeTarget::resolve(None, Some(name)).is_err());
            assert!(CliPipeTarget::resolve(Some("custom"), Some(name)).is_err());
            let path = format!("MioCube.Cli.{name}");
            assert!(CliPipeTarget::resolve(Some(&path), None).is_err());
            assert!(CliPipeTarget::resolve(Some(&path), Some("valid")).is_err());
        }
        for pipe in [
            "",
            ".",
            "..",
            r"\\server\pipe\p",
            r"\\.\pipe\",
            "a/b",
            "a\0b",
        ] {
            assert!(CliPipeTarget::resolve(Some(pipe), None).is_err());
        }
        let service = "Test_1.2";
        let path = ServicePipe::Cli.path(service);
        assert_eq!(
            CliPipeTarget::resolve(Some(&path), None),
            CliPipeTarget::resolve(None, Some(service))
        );
        assert!(CliPipeTarget::profile_path("S-1-5-21", &"x".repeat(256)).is_err());
        let path = CliPipeTarget::profile_path("S-1-5-21", "work").unwrap();
        assert_eq!(
            CliPipeTarget::resolve(Some(&path), None),
            Ok(CliPipeTarget::Standalone { path })
        );
    }
}

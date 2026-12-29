//! Preferences owned by the UI user's profile, independent of the node.

use std::{
    collections::BTreeSet,
    fs, io,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use miocube_types::host_ipc::AclService;

const FILE_NAME: &str = "ui-preferences.json";
static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeshSiteBookmark {
    pub route_id: String,
    pub ipv4: String,
    pub port: Option<u16>,
    pub label: String,
}

impl MeshSiteBookmark {
    fn to_json(&self) -> serde_json::Value {
        let mut obj = serde_json::Map::new();
        obj.insert(
            "route_id".into(),
            serde_json::Value::String(self.route_id.clone()),
        );
        obj.insert("ipv4".into(), serde_json::Value::String(self.ipv4.clone()));
        if let Some(port) = self.port {
            obj.insert("port".into(), serde_json::Value::from(port));
        }
        obj.insert(
            "label".into(),
            serde_json::Value::String(self.label.clone()),
        );
        serde_json::Value::Object(obj)
    }

    fn from_json(value: &serde_json::Value) -> Option<Self> {
        let route_id = value.get("route_id")?.as_str()?.to_owned();
        let ipv4 = value.get("ipv4")?.as_str()?.to_owned();
        let label = value
            .get("label")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let port = match value.get("port") {
            None | Some(serde_json::Value::Null) => None,
            Some(v) => {
                let raw = v.as_u64()?;
                u16::try_from(raw).ok()
            }
        };
        if route_id.trim().is_empty() || ipv4.trim().is_empty() {
            return None;
        }
        Some(Self {
            route_id,
            ipv4,
            port,
            label,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DevSecondaryLauncher {
    #[default]
    VsCode,
    Cursor,
    Zed,
    Windsurf,
    Custom { label: String, template: String },
    Hidden,
}

impl DevSecondaryLauncher {
    pub fn label(&self) -> &str {
        match self {
            Self::VsCode => "VS Code",
            Self::Cursor => "Cursor",
            Self::Zed => "Zed",
            Self::Windsurf => "Windsurf",
            Self::Custom { label, .. } => {
                if label.trim().is_empty() {
                    "自定义编辑器"
                } else {
                    label.as_str()
                }
            }
            Self::Hidden => "不显示",
        }
    }

    pub const fn kind_str(&self) -> &'static str {
        match self {
            Self::VsCode => "vscode",
            Self::Cursor => "cursor",
            Self::Zed => "zed",
            Self::Windsurf => "windsurf",
            Self::Custom { .. } => "custom",
            Self::Hidden => "hidden",
        }
    }

    pub const fn is_hidden(&self) -> bool {
        matches!(self, Self::Hidden)
    }

    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Self::VsCode => serde_json::Value::String("vscode".into()),
            Self::Cursor => serde_json::Value::String("cursor".into()),
            Self::Zed => serde_json::Value::String("zed".into()),
            Self::Windsurf => serde_json::Value::String("windsurf".into()),
            Self::Hidden => serde_json::Value::String("hidden".into()),
            Self::Custom { label, template } => serde_json::json!({
                "kind": "custom",
                "label": label,
                "template": template,
            }),
        }
    }

    pub fn from_json(value: &serde_json::Value) -> Option<Self> {
        if let Some(raw) = value.as_str() {
            return match raw {
                "vscode" => Some(Self::VsCode),
                "cursor" => Some(Self::Cursor),
                "zed" => Some(Self::Zed),
                "windsurf" => Some(Self::Windsurf),
                "hidden" => Some(Self::Hidden),
                _ => None,
            };
        }
        let obj = value.as_object()?;
        match obj.get("kind").and_then(serde_json::Value::as_str)? {
            "vscode" => Some(Self::VsCode),
            "cursor" => Some(Self::Cursor),
            "zed" => Some(Self::Zed),
            "windsurf" => Some(Self::Windsurf),
            "hidden" => Some(Self::Hidden),
            "custom" => {
                let template = obj.get("template")?.as_str()?;
                if template.trim().is_empty() {
                    return None;
                }
                let label = obj
                    .get("label")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                Some(Self::Custom {
                    label,
                    template: template.to_owned(),
                })
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevWebBookmark {
    pub id: String,
    pub peer: String,
    pub title: String,
    pub url: String,
}

impl DevWebBookmark {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "peer": self.peer,
            "title": self.title,
            "url": self.url,
        })
    }

    pub fn from_json(value: &serde_json::Value) -> Option<Self> {
        let id = value.get("id")?.as_str()?.to_owned();
        let peer = value.get("peer")?.as_str()?.to_owned();
        let url = value.get("url")?.as_str()?.to_owned();
        let title = value
            .get("title")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if id.trim().is_empty() || peer.trim().is_empty() || url.trim().is_empty() {
            return None;
        }
        Some(Self {
            id,
            peer,
            title,
            url,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiPreferences {
    pub close_to_tray: bool,
    pub developer_debug: bool,
    pub notification_preview: miocube_types::notifications::NotificationPreviewPolicy,
    pub dev_lens_enabled: bool,
    pub mesh_lens_enabled: bool,
    pub preferred_terminal: String,
    pub dev_secondary_launcher: DevSecondaryLauncher,
    pub dev_web_bookmarks: Vec<DevWebBookmark>,
    pub notif_allow_dismiss: bool,
    pub notif_allow_reply: bool,
    pub notif_muted_until_ms: Option<u64>,
    pub mesh_bookmarks: Vec<MeshSiteBookmark>,
    pub mesh_l1_guide_dismissed: bool,
    pub hidden_daily_cards: BTreeSet<AclService>,
    pub appearance_mode: crate::theme_v4::AppearanceMode,
    pub accent_preset: crate::theme_v4::AccentPreset,
    pub use_dynamic_system_accent: bool,
    pub dismissed_slow_peers: BTreeSet<String>,
    pub dismissed_capability_faults: BTreeSet<String>,
}

impl Default for UiPreferences {
    fn default() -> Self {
        let default_theme = crate::theme_v4::ThemeConfig::default();
        Self {
            close_to_tray: crate::DEFAULT_CLOSE_TO_TRAY,
            developer_debug: false,
            notification_preview: Default::default(),
            dev_lens_enabled: false,
            mesh_lens_enabled: false,
            preferred_terminal: "system".into(),
            dev_secondary_launcher: DevSecondaryLauncher::default(),
            dev_web_bookmarks: Vec::new(),
            notif_allow_dismiss: true,
            notif_allow_reply: true,
            notif_muted_until_ms: None,
            mesh_bookmarks: Vec::new(),
            mesh_l1_guide_dismissed: false,
            hidden_daily_cards: BTreeSet::new(),
            appearance_mode: default_theme.appearance,
            accent_preset: default_theme.accent,
            use_dynamic_system_accent: default_theme.use_dynamic_system_accent,
            dismissed_slow_peers: BTreeSet::new(),
            dismissed_capability_faults: BTreeSet::new(),
        }
    }
}

fn parse_daily_card_service(raw: &str) -> Option<AclService> {
    match raw {
        "desktop_input" => Some(AclService::DesktopInput),
        "desktop_stream" => Some(AclService::DesktopStream),
        "clipboard" => Some(AclService::Clipboard),
        "notifications" => Some(AclService::Notifications),
        "files" => Some(AclService::Files),
        _ => None,
    }
}

impl UiPreferences {
    pub fn to_json(&self) -> serde_json::Value {
        let hidden_daily_cards: Vec<&'static str> = self
            .hidden_daily_cards
            .iter()
            .copied()
            .filter(|svc| parse_daily_card_service(svc.as_str()).is_some())
            .map(AclService::as_str)
            .collect();
        serde_json::json!({
            "close_to_tray": self.close_to_tray,
            "developer_debug": self.developer_debug,
            "notification_preview": self.notification_preview,
            "dev_lens_enabled": self.dev_lens_enabled,
            "mesh_lens_enabled": self.mesh_lens_enabled,
            "preferred_terminal": self.preferred_terminal,
            "dev_secondary_launcher": self.dev_secondary_launcher.to_json(),
            "dev_web_bookmarks": self.dev_web_bookmarks.iter().map(DevWebBookmark::to_json).collect::<Vec<_>>(),
            "notif_allow_dismiss": self.notif_allow_dismiss,
            "notif_allow_reply": self.notif_allow_reply,
            "notif_muted_until_ms": self.notif_muted_until_ms,
            "mesh_bookmarks": self.mesh_bookmarks.iter().map(MeshSiteBookmark::to_json).collect::<Vec<_>>(),
            "mesh_l1_guide_dismissed": self.mesh_l1_guide_dismissed,
            "hidden_daily_cards": hidden_daily_cards,
            "appearance_mode": self.appearance_mode.as_str(),
            "accent_preset": self.accent_preset.as_str(),
            "use_dynamic_system_accent": self.use_dynamic_system_accent,
            "dismissed_slow_peers": self.dismissed_slow_peers.iter().collect::<Vec<_>>(),
            "dismissed_capability_faults": self.dismissed_capability_faults.iter().collect::<Vec<_>>(),
        })
    }

    /// Ignore legacy and unknown keys; default a missing or invalid value.
    pub fn from_json(value: &serde_json::Value) -> Self {
        let defaults = Self::default();
        let preferred_terminal = value["preferred_terminal"]
            .as_str()
            .filter(|v| matches!(*v, "system" | "wt" | "ghostty" | "wezterm" | "copy_only"))
            .map(ToOwned::to_owned)
            .unwrap_or(defaults.preferred_terminal);
        let dev_secondary_launcher = value
            .get("dev_secondary_launcher")
            .and_then(DevSecondaryLauncher::from_json)
            .unwrap_or(defaults.dev_secondary_launcher);
        let dev_web_bookmarks = value
            .get("dev_web_bookmarks")
            .and_then(serde_json::Value::as_array)
            .map(|items| items.iter().filter_map(DevWebBookmark::from_json).collect())
            .unwrap_or_default();
        let notif_muted_until_ms = value["notif_muted_until_ms"]
            .as_u64()
            .filter(|&ms| ms > 0);
        let mesh_bookmarks = value["mesh_bookmarks"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(MeshSiteBookmark::from_json)
                    .collect()
            })
            .unwrap_or_default();
        let hidden_daily_cards = value["hidden_daily_cards"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .filter_map(parse_daily_card_service)
                    .collect::<BTreeSet<_>>()
            })
            .unwrap_or_default();
        let dismissed_slow_peers = value["dismissed_slow_peers"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect::<BTreeSet<_>>()
            })
            .unwrap_or_default();
        let dismissed_capability_faults = value["dismissed_capability_faults"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect::<BTreeSet<_>>()
            })
            .unwrap_or_default();
        Self {
            notification_preview: serde_json::from_value(value["notification_preview"].clone())
                .unwrap_or_default(),
            close_to_tray: value["close_to_tray"]
                .as_bool()
                .unwrap_or(defaults.close_to_tray),
            developer_debug: value["developer_debug"]
                .as_bool()
                .unwrap_or(defaults.developer_debug),
            dev_lens_enabled: value["dev_lens_enabled"]
                .as_bool()
                .unwrap_or(defaults.dev_lens_enabled),
            mesh_lens_enabled: value["mesh_lens_enabled"]
                .as_bool()
                .unwrap_or(defaults.mesh_lens_enabled),
            preferred_terminal,
            dev_secondary_launcher,
            dev_web_bookmarks,
            notif_allow_dismiss: value["notif_allow_dismiss"]
                .as_bool()
                .unwrap_or(defaults.notif_allow_dismiss),
            notif_allow_reply: value["notif_allow_reply"]
                .as_bool()
                .unwrap_or(defaults.notif_allow_reply),
            notif_muted_until_ms,
            mesh_bookmarks,
            mesh_l1_guide_dismissed: value["mesh_l1_guide_dismissed"]
                .as_bool()
                .unwrap_or(defaults.mesh_l1_guide_dismissed),
            hidden_daily_cards,
            appearance_mode: value["appearance_mode"]
                .as_str()
                .and_then(crate::theme_v4::AppearanceMode::from_str)
                .unwrap_or(defaults.appearance_mode),
            accent_preset: value["accent_preset"]
                .as_str()
                .and_then(crate::theme_v4::AccentPreset::from_str)
                .unwrap_or(defaults.accent_preset),
            use_dynamic_system_accent: value["use_dynamic_system_accent"]
                .as_bool()
                .unwrap_or(defaults.use_dynamic_system_accent),
            dismissed_slow_peers,
            dismissed_capability_faults,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiPreferencesStore {
    path: PathBuf,
}

impl UiPreferencesStore {
    /// `path` is a preferences file in the UI user's profile, not a node data path.
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn for_current_user() -> Option<Self> {
        let dir = user_writable_prefs_dir(nsh_core::element::data_dir().as_deref());
        dir.map(|d| Self::new(d.join(FILE_NAME)))
    }

    pub fn load(&self) -> UiPreferences {
        fs::read_to_string(&self.path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .map(|value| UiPreferences::from_json(&value))
            .unwrap_or_default()
    }

    /// Replace the previous preferences only after a complete write. Keeping
    /// the temporary file beside the destination makes publication a rename.
    pub fn save(&self, prefs: &UiPreferences) -> io::Result<()> {
        let parent = self
            .path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;

        let mut json = serde_json::to_string_pretty(&prefs.to_json()).map_err(io::Error::other)?;
        json.push('\n');

        let (temp, mut file) = loop {
            let temp = parent.join(format!(
                ".ui-preferences-{}-{}.tmp",
                std::process::id(),
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed),
            ));
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)
            {
                Ok(file) => break (temp, file),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        };
        let result = file
            .write_all(json.as_bytes())
            .and_then(|()| file.sync_all());
        drop(file); // Close the temporary handle before renaming on Windows.
        let result = result.and_then(|()| fs::rename(&temp, &self.path));
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }
}

/// Resolves the UI user's standard local preferences directory. Call from the
/// interactive host, never from the service or desktop agent.
#[cfg(windows)]
pub fn default_user_prefs_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|path| path.join("AppData").join("Local"))
        })
        .or_else(|| {
            std::env::var_os("APPDATA")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        })
        .map(|path| path.join(crate::APP_ID))
}

/// Resolves the UI user's standard local preferences file. Call from the
/// interactive host, never from the service or desktop agent.
#[cfg(windows)]
pub fn default_user_prefs_path() -> Option<PathBuf> {
    default_user_prefs_dir().map(|path| path.join(FILE_NAME))
}

/// Returns a directory writable by the current interactive UI user.
///
/// On Windows, `--data-dir` may point to the hardened machine service directory
/// (`C:\ProgramData\MioCube`, writable only by `SYSTEM` and `Administrators`).
/// Detect protected machine directories and redirect user-scoped preferences
/// (`ui-preferences.json`, `desktop-stream-viewer-prefs.json`) into the user's
/// `%LOCALAPPDATA%\org.miocube.onboarding` directory instead.
pub fn user_writable_prefs_dir(candidate: Option<&Path>) -> Option<PathBuf> {
    let candidate = candidate.filter(|dir| !dir.as_os_str().is_empty());
    #[cfg(windows)]
    {
        if let Some(dir) = candidate
            && !is_protected_windows_machine_dir(dir)
        {
            return Some(dir.to_path_buf());
        }
        if let Some(dir) = default_user_prefs_dir() {
            return Some(dir);
        }
        return candidate.map(Path::to_path_buf);
    }
    #[cfg(target_os = "android")]
    {
        return candidate
            .map(Path::to_path_buf)
            .or_else(|| crate::android_bridge::app_data_dir().map(Path::to_path_buf));
    }
    #[cfg(not(any(windows, target_os = "android")))]
    {
        candidate.map(Path::to_path_buf)
    }
}

fn normalize_windows_path_for_prefix(raw: &str) -> String {
    let replaced = raw.replace('/', "\\");
    let stripped = if let Some(rest) = replaced
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| replaced.strip_prefix(r"\\?\unc\"))
    {
        format!(r"\\{rest}")
    } else if let Some(rest) = replaced.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        replaced
    };

    let bytes = stripped.as_bytes();
    let (prefix, tail) = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        (
            format!("{}:", (bytes[0] as char).to_ascii_lowercase()),
            &stripped[2..],
        )
    } else {
        (String::new(), stripped.as_str())
    };

    let mut stack: Vec<String> = Vec::new();
    for seg in tail.split('\\') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            stack.pop();
            continue;
        }
        stack.push(seg.to_ascii_lowercase());
    }

    if prefix.is_empty() {
        stack.join("\\")
    } else if stack.is_empty() {
        format!("{prefix}\\")
    } else {
        format!("{prefix}\\{}", stack.join("\\"))
    }
}

/// Checks whether `dir` lives inside Windows `%ProgramData%` (or `C:\ProgramData`),
/// which holds machine-level service data protected against non-admin writes.
pub fn is_protected_windows_machine_dir(dir: &Path) -> bool {
    let normalized = normalize_windows_path_for_prefix(&dir.to_string_lossy());
    if normalized.is_empty() {
        return false;
    }
    if let Some(pd) = std::env::var_os("ProgramData") {
        let pd_norm = normalize_windows_path_for_prefix(&pd.to_string_lossy());
        let pd_norm = pd_norm.trim_end_matches('\\');
        if !pd_norm.is_empty()
            && (normalized == pd_norm || normalized.starts_with(&format!("{pd_norm}\\")))
        {
            return true;
        }
    }
    normalized == "c:\\programdata" || normalized.starts_with("c:\\programdata\\")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) struct TestProfile(PathBuf);

    impl TestProfile {
        pub(crate) fn new() -> Self {
            loop {
                let path = std::env::temp_dir().join(format!(
                    "miocube-ui-prefs-{}-{}",
                    std::process::id(),
                    NEXT_TEMP.fetch_add(1, Ordering::Relaxed),
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("create test profile: {error}"),
                }
            }
        }

        pub(crate) fn store(&self) -> UiPreferencesStore {
            UiPreferencesStore::new(self.0.join(FILE_NAME))
        }
    }

    impl Drop for TestProfile {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn missing_file_loads_v3_defaults() {
        let profile = TestProfile::new();
        let prefs = profile.store().load();
        assert!(prefs.close_to_tray);
        assert!(!prefs.developer_debug);
        assert_eq!(prefs.notif_muted_until_ms, None);
    }

    #[test]
    fn preferences_round_trip_and_replace_the_existing_file() {
        let profile = TestProfile::new();
        let store = UiPreferencesStore::new(profile.0.join("config").join(FILE_NAME));
        for close_to_tray in [false, true] {
            let prefs = UiPreferences {
                close_to_tray,
                developer_debug: !close_to_tray,
                ..Default::default()
            };
            store.save(&prefs).unwrap();
            let saved = fs::read_to_string(&store.path).unwrap();
            assert!(saved.ends_with('\n'));
            let parsed = serde_json::from_str::<serde_json::Value>(&saved).unwrap();
            assert_eq!(parsed["close_to_tray"], serde_json::json!(close_to_tray));
            assert_eq!(parsed["developer_debug"], serde_json::json!(!close_to_tray));
            assert_eq!(
                parsed["notification_preview"],
                serde_json::json!("when_unlocked")
            );
            assert_eq!(UiPreferencesStore::new(store.path.clone()).load(), prefs);
        }
        assert_eq!(fs::read_dir(profile.0.join("config")).unwrap().count(), 1);
    }

    #[test]
    fn corrupt_file_falls_back_to_defaults() {
        let profile = TestProfile::new();
        let store = profile.store();
        for corrupt in ["{", "null", "[]"] {
            fs::write(&store.path, corrupt).unwrap();
            assert_eq!(store.load(), UiPreferences::default());
        }
    }

    #[test]
    fn legacy_appearance_is_ignored_without_discarding_close_to_tray() {
        let profile = TestProfile::new();
        let store = profile.store();
        for (json, close_to_tray) in [
            (r#"{"appearance":"unknown","close_to_tray":false}"#, false),
            (r#"{"appearance":"dark","close_to_tray":false}"#, false),
            (
                r#"{"appearance":"system","close_to_tray":"false","future":1}"#,
                true,
            ),
            (r#"{"appearance":"light"}"#, true),
            (r#"{"developer_debug":"true","close_to_tray":false}"#, false),
        ] {
            fs::write(&store.path, json).unwrap();
            let prefs = store.load();
            assert_eq!(prefs.close_to_tray, close_to_tray);
            assert!(!prefs.developer_debug);
        }
    }

    #[test]
    fn notif_muted_until_ms_round_trips_and_ignores_legacy_clipboard_keys() {
        let profile = TestProfile::new();
        let store = profile.store();
        fs::write(
            &store.path,
            r#"{"clipboard_allow_text":false,"clipboard_max_file_mb":50,"notif_muted_until_ms":1800000000000}"#,
        )
        .unwrap();
        let loaded = store.load();
        assert_eq!(loaded.notif_muted_until_ms, Some(1_800_000_000_000));

        store.save(&loaded).unwrap();
        let saved = fs::read_to_string(&store.path).unwrap();
        let parsed = serde_json::from_str::<serde_json::Value>(&saved).unwrap();
        assert_eq!(
            parsed["notif_muted_until_ms"],
            serde_json::json!(1_800_000_000_000u64)
        );
        for legacy in [
            "clipboard_allow_text",
            "clipboard_allow_image",
            "clipboard_allow_file",
            "clipboard_max_file_mb",
        ] {
            assert!(parsed.get(legacy).is_none(), "legacy key should be omitted: {legacy}");
        }

        for invalid in [
            r#"{"notif_muted_until_ms":null}"#,
            r#"{"notif_muted_until_ms":0}"#,
            r#"{"notif_muted_until_ms":"soon"}"#,
        ] {
            fs::write(&store.path, invalid).unwrap();
            assert_eq!(store.load().notif_muted_until_ms, None);
        }
    }

    #[test]
    fn mesh_bookmarks_and_l1_guide_round_trip_and_filter_dirty_entries() {
        let prefs = UiPreferences {
            mesh_bookmarks: vec![
                MeshSiteBookmark {
                    route_id: "office".into(),
                    ipv4: "192.168.10.10".into(),
                    port: Some(8080),
                    label: "NAS 管理".into(),
                },
                MeshSiteBookmark {
                    route_id: "office".into(),
                    ipv4: "192.168.10.20".into(),
                    port: None,
                    label: "路由器".into(),
                },
            ],
            mesh_l1_guide_dismissed: true,
            ..Default::default()
        };
        let encoded = prefs.to_json();
        assert_eq!(encoded["mesh_l1_guide_dismissed"], serde_json::json!(true));
        let decoded = UiPreferences::from_json(&encoded);
        assert_eq!(decoded.mesh_bookmarks, prefs.mesh_bookmarks);
        assert!(decoded.mesh_l1_guide_dismissed);

        let dirty = UiPreferences::from_json(&serde_json::json!({
            "mesh_bookmarks": [
                {"route_id": " ", "ipv4": "192.168.10.1", "label": "empty route"},
                {"route_id": "office", "ipv4": "", "label": "empty ip"},
                {"route_id": "office", "ipv4": "192.168.10.2", "port": 443, "label": "ok"}
            ],
            "mesh_l1_guide_dismissed": "not-bool"
        }));
        assert_eq!(dirty.mesh_bookmarks.len(), 1);
        assert_eq!(dirty.mesh_bookmarks[0].ipv4, "192.168.10.2");
        assert_eq!(dirty.mesh_bookmarks[0].port, Some(443));
        assert!(!dirty.mesh_l1_guide_dismissed);

        let malformed = UiPreferences::from_json(&serde_json::json!({
            "mesh_bookmarks": "invalid"
        }));
        assert!(malformed.mesh_bookmarks.is_empty());
    }

    #[test]
    fn detects_protected_windows_programdata_directories() {
        assert!(is_protected_windows_machine_dir(Path::new(
            r"C:\ProgramData\MioCube"
        )));
        assert!(is_protected_windows_machine_dir(Path::new(
            r"\\?\C:\ProgramData\MioCube"
        )));
        assert!(is_protected_windows_machine_dir(Path::new(
            r"C:\\ProgramData\\MioCube"
        )));
        assert!(is_protected_windows_machine_dir(Path::new(
            r"C:\Users\..\ProgramData\MioCube"
        )));
        assert!(is_protected_windows_machine_dir(Path::new(
            "c:/programdata/miocube/node"
        )));
        assert!(is_protected_windows_machine_dir(Path::new(
            r"C:\ProgramData"
        )));
        assert!(!is_protected_windows_machine_dir(Path::new(
            r"C:\ProgramData\..\Users\stati\AppData\Local"
        )));
        assert!(!is_protected_windows_machine_dir(Path::new(
            r"C:\Users\stati\AppData\Local\org.miocube.onboarding"
        )));
        assert!(!is_protected_windows_machine_dir(Path::new(
            "/home/js/.config/miocube"
        )));
    }

    #[test]
    fn hidden_daily_cards_round_trip_and_filter_non_daily_entries() {
        let mut hidden = BTreeSet::new();
        hidden.insert(AclService::Clipboard);
        hidden.insert(AclService::Files);
        hidden.insert(AclService::TcpForward); // non-daily must be dropped on encode
        let prefs = UiPreferences {
            hidden_daily_cards: hidden,
            ..Default::default()
        };
        let encoded = prefs.to_json();
        assert_eq!(
            encoded["hidden_daily_cards"],
            serde_json::json!(["files", "clipboard"])
        );
        let decoded = UiPreferences::from_json(&encoded);
        assert_eq!(
            decoded.hidden_daily_cards,
            BTreeSet::from([AclService::Clipboard, AclService::Files])
        );

        let dirty = UiPreferences::from_json(&serde_json::json!({
            "hidden_daily_cards": ["desktop_input", "tcp_forward", "unknown", 123, "notifications"]
        }));
        assert_eq!(
            dirty.hidden_daily_cards,
            BTreeSet::from([AclService::DesktopInput, AclService::Notifications])
        );

        let malformed = UiPreferences::from_json(&serde_json::json!({
            "hidden_daily_cards": "files"
        }));
        assert!(malformed.hidden_daily_cards.is_empty());
    }

    #[test]
    fn theme_preferences_round_trip_all_modes_and_accents() {
        use crate::theme_v4::{AccentPreset, AppearanceMode};

        let profile = TestProfile::new();
        let store = profile.store();
        for appearance_mode in AppearanceMode::ALL {
            for accent_preset in AccentPreset::ALL {
                for use_dynamic_system_accent in [false, true] {
                    let prefs = UiPreferences {
                        appearance_mode,
                        accent_preset,
                        use_dynamic_system_accent,
                        ..Default::default()
                    };
                    store.save(&prefs).unwrap();
                    let raw = fs::read_to_string(&store.path).unwrap();
                    let parsed = serde_json::from_str::<serde_json::Value>(&raw).unwrap();
                    assert_eq!(
                        parsed["appearance_mode"],
                        serde_json::json!(appearance_mode.as_str())
                    );
                    assert_eq!(
                        parsed["accent_preset"],
                        serde_json::json!(accent_preset.as_str())
                    );
                    assert_eq!(
                        parsed["use_dynamic_system_accent"],
                        serde_json::json!(use_dynamic_system_accent)
                    );
                    let reloaded = store.load();
                    assert_eq!(reloaded.appearance_mode, appearance_mode);
                    assert_eq!(reloaded.accent_preset, accent_preset);
                    assert_eq!(reloaded.use_dynamic_system_accent, use_dynamic_system_accent);
                }
            }
        }
    }

    #[test]
    fn theme_preferences_fall_back_on_dirty_values() {
        let defaults = UiPreferences::default();
        let dirty = UiPreferences::from_json(&serde_json::json!({
            "appearance": "dark",
            "appearance_mode": "midnight",
            "accent_preset": "ultraviolet",
            "use_dynamic_system_accent": "yes",
            "close_to_tray": false
        }));
        assert_eq!(dirty.appearance_mode, defaults.appearance_mode);
        assert_eq!(dirty.accent_preset, defaults.accent_preset);
        assert_eq!(
            dirty.use_dynamic_system_accent,
            defaults.use_dynamic_system_accent
        );
        assert!(!dirty.close_to_tray);

        let wrong_types = UiPreferences::from_json(&serde_json::json!({
            "appearance_mode": 42,
            "accent_preset": true,
            "use_dynamic_system_accent": null
        }));
        assert_eq!(wrong_types.appearance_mode, defaults.appearance_mode);
        assert_eq!(wrong_types.accent_preset, defaults.accent_preset);
        assert_eq!(
            wrong_types.use_dynamic_system_accent,
            defaults.use_dynamic_system_accent
        );
    }

    #[test]
    fn dev_secondary_launcher_and_web_bookmarks_round_trip_and_handle_dirty_json() {
        let launchers = [
            DevSecondaryLauncher::VsCode,
            DevSecondaryLauncher::Cursor,
            DevSecondaryLauncher::Zed,
            DevSecondaryLauncher::Windsurf,
            DevSecondaryLauncher::Custom {
                label: "Neovim".into(),
                template: "nvim {host}".into(),
            },
            DevSecondaryLauncher::Hidden,
        ];
        for launcher in launchers {
            let prefs = UiPreferences {
                dev_secondary_launcher: launcher.clone(),
                ..Default::default()
            };
            let encoded = prefs.to_json();
            let decoded = UiPreferences::from_json(&encoded);
            assert_eq!(decoded.dev_secondary_launcher, launcher);
            assert!(!decoded.dev_secondary_launcher.label().is_empty());
        }

        // Object form for presets and blank custom label fallback
        assert_eq!(
            DevSecondaryLauncher::from_json(&serde_json::json!({"kind": "cursor"})),
            Some(DevSecondaryLauncher::Cursor)
        );
        let blank_label_custom = DevSecondaryLauncher::Custom {
            label: "  ".into(),
            template: "code --remote ssh-remote+{host}".into(),
        };
        assert_eq!(blank_label_custom.label(), "自定义编辑器");

        // Dirty/corrupt launcher values fall back cleanly to default (VsCode)
        for bad in [
            serde_json::json!({"dev_secondary_launcher": "unknown"}),
            serde_json::json!({"dev_secondary_launcher": 123}),
            serde_json::json!({"dev_secondary_launcher": {"kind": "custom", "label": "X", "template": "  "}}),
            serde_json::json!({"dev_secondary_launcher": {"kind": "custom"}}),
            serde_json::json!({}),
        ] {
            let decoded = UiPreferences::from_json(&bad);
            assert_eq!(decoded.dev_secondary_launcher, DevSecondaryLauncher::VsCode);
        }

        // DevWebBookmark round-trip and dirty filtering
        let bookmarks = vec![
            DevWebBookmark {
                id: "bm-1".into(),
                peer: "peer-a".into(),
                title: "Grafana".into(),
                url: "http://127.0.0.1:3000".into(),
            },
            DevWebBookmark {
                id: "bm-2".into(),
                peer: "peer-b".into(),
                title: String::new(),
                url: "https://admin.local".into(),
            },
        ];
        let prefs = UiPreferences {
            dev_web_bookmarks: bookmarks.clone(),
            ..Default::default()
        };
        let decoded = UiPreferences::from_json(&prefs.to_json());
        assert_eq!(decoded.dev_web_bookmarks, bookmarks);

        let dirty = UiPreferences::from_json(&serde_json::json!({
            "dev_web_bookmarks": [
                {"id": " ", "peer": "peer-a", "title": "bad id", "url": "http://localhost:8080"},
                {"id": "ok-1", "peer": "", "title": "bad peer", "url": "http://localhost:8080"},
                {"id": "ok-2", "peer": "peer-a", "title": "bad url", "url": "   "},
                {"id": "ok-3", "peer": "peer-a", "title": "Good", "url": "http://127.0.0.1:8080"}
            ]
        }));
        assert_eq!(dirty.dev_web_bookmarks.len(), 1);
        assert_eq!(dirty.dev_web_bookmarks[0].id, "ok-3");
        assert_eq!(dirty.dev_web_bookmarks[0].title, "Good");

        let malformed = UiPreferences::from_json(&serde_json::json!({
            "dev_web_bookmarks": "not-an-array"
        }));
        assert!(malformed.dev_web_bookmarks.is_empty());
    }
}

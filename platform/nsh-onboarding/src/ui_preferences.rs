//! Preferences owned by the UI user's profile, independent of the node.

use std::{
    fs, io,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

const FILE_NAME: &str = "ui-preferences.json";
static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiPreferences {
    pub close_to_tray: bool,
    pub developer_debug: bool,
    pub notification_preview: miocube_types::notifications::NotificationPreviewPolicy,
}

impl Default for UiPreferences {
    fn default() -> Self {
        Self {
            close_to_tray: crate::DEFAULT_CLOSE_TO_TRAY,
            developer_debug: false,
            notification_preview: Default::default(),
        }
    }
}

impl UiPreferences {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "close_to_tray": self.close_to_tray,
            "developer_debug": self.developer_debug,
            "notification_preview": self.notification_preview,
        })
    }

    /// Ignore legacy and unknown keys; default a missing or invalid value.
    pub fn from_json(value: &serde_json::Value) -> Self {
        let defaults = Self::default();
        Self {
            notification_preview: serde_json::from_value(value["notification_preview"].clone())
                .unwrap_or_default(),
            close_to_tray: value["close_to_tray"]
                .as_bool()
                .unwrap_or(defaults.close_to_tray),
            developer_debug: value["developer_debug"]
                .as_bool()
                .unwrap_or(defaults.developer_debug),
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
        let path = nsh_core::element::data_dir().map(|dir| dir.join(FILE_NAME));
        #[cfg(windows)]
        let path = path.or_else(default_user_prefs_path);
        #[cfg(target_os = "android")]
        let path =
            path.or_else(|| crate::android_bridge::app_data_dir().map(|d| d.join(FILE_NAME)));
        path.map(Self::new)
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

/// Resolves the UI user's standard local preferences file. Call from the
/// interactive host, never from the service or desktop agent.
#[cfg(windows)]
pub fn default_user_prefs_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(|path| path.join(crate::APP_ID).join(FILE_NAME))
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
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&saved).unwrap(),
                serde_json::json!({
                    "close_to_tray": close_to_tray,
                    "developer_debug": !close_to_tray,
                    "notification_preview": "when_unlocked",
                }),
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
}

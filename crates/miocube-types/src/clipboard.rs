//! Clipboard status as reported to the companion UI.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ClipboardCapability {
    pub backend: String,
    pub read: bool,
    pub write: bool,
    pub reason: Option<String>,
    pub formats: Vec<String>,
    pub max_text_bytes: usize,
}
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    PlainUtf8,
    HtmlFragment,
    ImagePng,
    FileSelection,
}
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ClipboardStatus {
    pub capability: ClipboardCapability,
    pub enabled: bool,
    #[serde(default)]
    pub current_formats: Vec<Format>,
    pub announced: u64,
    pub received: u64,
    pub installed: u64,
    pub served: u64,
    pub body_bytes: u64,
    pub rendered: u64,
    pub failed: u64,
    #[serde(default)]
    pub paste_rate_bytes_per_sec: u64,
    #[serde(default)]
    pub paste_active: bool,
    #[serde(default)]
    pub last_error: Option<String>,
}

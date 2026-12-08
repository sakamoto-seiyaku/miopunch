use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum FileError {
    #[error("cancelled")]
    Cancelled,
    #[error("access_revoked")]
    AccessRevoked,
    #[error("service_disabled")]
    ServiceDisabled,
    #[error("busy")]
    Busy,
    #[error("source_failed")]
    SourceFailed,
    #[error("save_failed")]
    SaveFailed,
    #[error("invalid_file")]
    InvalidFile,
    #[error("destination already exists")]
    NameConflict,
    #[error("directory transfer is unsupported")]
    UnsupportedDirectory,
    #[error("integrity_mismatch")]
    IntegrityMismatch,
    #[error("interrupted")]
    Interrupted,
    #[error("paused")]
    Paused,
    #[error("not_sent")]
    NotSent,
    #[error("result_unconfirmed")]
    ResultUnconfirmed,
    #[error("rejected")]
    Rejected,
    #[error("restart_required")]
    RestartRequired,
    #[error("unknown_task")]
    UnknownTask,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileReceipt {
    pub id: String,
    pub size: u64,
    pub sha256: String,
    pub saved_name: String,
}

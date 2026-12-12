use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::files::{FileError, FileReceipt};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ServiceFilesSnapshot {
    pub targets: Vec<String>,
    #[serde(default)]
    pub allowed_peers: Vec<String>,
    pub receiving: bool,
    pub shares: Vec<FileShareStatusDto>,
    pub tasks: Vec<FileTaskStatusDto>,
    pub receive_folder: Option<Result<(FileReceiveFolderDto, PathBuf), String>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FileReceiveFolderDto {
    SystemDownloads,
    ChosenDirectory { path: PathBuf },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStateDto {
    AwaitingApproval,
    Preparing,
    Transferring,
    Interrupted,
    Paused,
    Saving,
    CheckingResult,
    Cancelling,
    Complete,
    NotSent,
    ResultUnconfirmed,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileTaskStatusDto {
    pub id: String,
    pub direction: String,
    pub peer: String,
    pub name: String,
    pub directory: bool,
    pub size: u64,
    pub bytes: u64,
    pub state: FileStateDto,
    pub attempts: u32,
    pub resumed_bytes: u64,
    pub receipt: Option<FileReceipt>,
    pub local_path: Option<PathBuf>,
    pub error: Option<FileError>,
    pub can_check_saved: bool,
    pub transport: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileShareStatusDto {
    pub id: u64,
    pub peer: String,
    pub items: Vec<FileShareItemDto>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileShareItemDto {
    pub entry_id: usize,
    pub task_id: String,
    pub name: String,
    pub size: u64,
    pub directory: bool,
    pub outcome: FileShareItemOutcomeDto,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FileShareItemOutcomeDto {
    Queued { waiting_for_slot: bool },
    NotStarted { reason: FileError },
    FailedToStart { reason: FileError },
    InvalidSource { detail: String },
    Task { status: Box<FileTaskStatusDto> },
}

impl FileStateDto {
    pub fn active(self) -> bool {
        self != Self::Paused && !self.terminal()
    }

    pub fn terminal(self) -> bool {
        matches!(
            self,
            Self::Complete
                | Self::NotSent
                | Self::ResultUnconfirmed
                | Self::Failed
                | Self::Cancelled
        )
    }
}

impl FileTaskStatusDto {
    /// The completed receive location on this node, if the adapter has one.
    pub fn saved_receive_path(&self) -> Option<&std::path::Path> {
        if self.state == FileStateDto::Complete && self.direction == "receive" {
            self.local_path.as_deref()
        } else {
            None
        }
    }
}

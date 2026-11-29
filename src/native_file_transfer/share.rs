use std::{collections::VecDeque, path::PathBuf, sync::Arc, sync::Mutex, time::Duration};

use serde::Serialize;

use super::{
    EndpointAddr, FileError, FileSelection, FileTaskStatus, NativeFiles, ResourceEndpoint,
};
use crate::{file_transfer::TASK_HISTORY, native_client::ClientError};

/// The source objects behind one picker or drop result.
pub struct OwnedFileSelection(Vec<FileSelection>);

impl OwnedFileSelection {
    pub async fn open(paths: Vec<PathBuf>) -> Result<Self, ClientError> {
        if paths.is_empty() {
            return Err(FileError::InvalidFile.into());
        }
        let mut files = Vec::with_capacity(paths.len());
        for path in paths {
            let file = FileSelection::open(&path)
                .await
                .map_err(|error| format!("{}: {error}", path.display()))?;
            files.push(file);
        }
        Ok(Self(files))
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(FileSelection::name)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FileShareStatus {
    pub id: u64,
    pub peer: String,
    pub items: Vec<FileShareItem>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FileShareItem {
    pub entry_id: usize,
    /// Allocated with the selection, including for files cancelled before start.
    pub task_id: String,
    pub name: String,
    pub size: u64,
    pub outcome: FileShareItemOutcome,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FileShareItemOutcome {
    Queued { waiting_for_slot: bool },
    NotStarted { reason: FileError },
    FailedToStart { reason: FileError },
    Task { status: Box<FileTaskStatus> },
}

impl FileShareItemOutcome {
    fn terminal(&self) -> bool {
        match self {
            Self::Queued { .. } => false,
            Self::Task { status } => status.state.terminal(),
            Self::NotStarted { .. } | Self::FailedToStart { .. } => true,
        }
    }
}

struct FileShare {
    id: u64,
    peer: String,
    items: Mutex<Vec<FileShareItem>>,
}

#[derive(Default)]
pub(super) struct FileShares(Mutex<VecDeque<Arc<FileShare>>>);

impl NativeFiles {
    pub fn submit_share(
        self: &Arc<Self>,
        resources: Arc<ResourceEndpoint>,
        address: EndpointAddr,
        id: u64,
        selection: OwnedFileSelection,
    ) -> Result<(), FileError> {
        let mut jobs = self.jobs.lock().unwrap();
        let peer = address.id.to_string();
        self.check_send(&peer)?;
        let group = Arc::new(FileShare {
            id,
            peer,
            items: Mutex::new(
                selection
                    .0
                    .iter()
                    .enumerate()
                    .map(|(entry_id, file)| FileShareItem {
                        entry_id,
                        task_id: Self::new_task_id(),
                        name: file.name.clone(),
                        size: file.size,
                        outcome: FileShareItemOutcome::Queued {
                            waiting_for_slot: false,
                        },
                    })
                    .collect(),
            ),
        });
        {
            let mut groups = self.shares.0.lock().unwrap();
            while groups.len() >= TASK_HISTORY {
                let Some(index) = groups.iter().position(|group| {
                    group
                        .items
                        .lock()
                        .unwrap()
                        .iter()
                        .all(|item| item.outcome.terminal())
                }) else {
                    break;
                };
                groups.remove(index);
            }
            groups.push_back(group.clone());
        }
        let service = self.clone();
        jobs.retain(|job| !job.is_finished());
        jobs.push(tokio::spawn(async move {
            for (entry_id, file) in selection.0.into_iter().enumerate() {
                group
                    .send_item(&service, &resources, &address, entry_id, file)
                    .await;
            }
        }));
        Ok(())
    }

    pub fn share_status(&self) -> Vec<FileShareStatus> {
        let groups = self.shares.0.lock().unwrap();
        groups
            .iter()
            .map(|group| {
                let state = group.items.lock().unwrap();
                let mut items = state.clone();
                for item in &mut items {
                    if let FileShareItemOutcome::Task { status } = &mut item.outcome
                        && !status.state.terminal()
                        && let Some(current) = self.tasks.status_for(&status.id)
                    {
                        **status = current;
                    }
                }
                FileShareStatus {
                    id: group.id,
                    peer: group.peer.clone(),
                    items,
                }
            })
            .collect()
    }

    pub fn cancel_share(&self, id: u64) -> Result<bool, FileError> {
        let groups = self.shares.0.lock().unwrap();
        let group = groups
            .iter()
            .find(|group| group.id == id)
            .ok_or(FileError::UnknownTask)?;
        let mut changed = false;
        for item in &mut *group.items.lock().unwrap() {
            match &item.outcome {
                FileShareItemOutcome::Queued { .. } => {
                    item.outcome = FileShareItemOutcome::NotStarted {
                        reason: FileError::Cancelled,
                    };
                    changed = true;
                }
                FileShareItemOutcome::Task { status } if !status.state.terminal() => {
                    changed |= self.tasks.cancel(&status.id)?;
                }
                _ => (),
            }
        }
        Ok(changed)
    }
}

impl FileShare {
    async fn send_item(
        &self,
        service: &Arc<NativeFiles>,
        resources: &Arc<ResourceEndpoint>,
        address: &EndpointAddr,
        entry_id: usize,
        file: FileSelection,
    ) {
        let task_id = self.items.lock().unwrap()[entry_id].task_id.clone();
        let task = FileTaskStatus::new(task_id, "send", self.peer.clone(), file.name, file.size);
        let cancel = loop {
            {
                // Starting and cancelling an item take the same group lock.
                let mut items = self.items.lock().unwrap();
                let outcome = &mut items[entry_id].outcome;
                let FileShareItemOutcome::Queued { waiting_for_slot } = outcome else {
                    return;
                };
                match service.begin_send(&task) {
                    Ok(cancel) => {
                        *outcome = FileShareItemOutcome::Task {
                            status: Box::new(task.clone()),
                        };
                        break cancel;
                    }
                    Err(FileError::Busy) => *waiting_for_slot = true,
                    Err(reason) => {
                        *outcome = FileShareItemOutcome::FailedToStart { reason };
                        return;
                    }
                }
            }
            // Other groups, incoming transfers and single-file hosts use the
            // same slots. Keep ownership of this source while waiting for one.
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let result = service
            .send_registered(
                resources.clone(),
                address.clone(),
                &task,
                file.source,
                cancel,
            )
            .await;
        let mut items = self.items.lock().unwrap();
        let status = service
            .tasks
            .finish_with(&task.id, &result, FileTaskStatus::clone)
            .expect("a running send owns its task slot until it finishes");
        items[entry_id].outcome = FileShareItemOutcome::Task {
            status: Box::new(status),
        };
    }
}

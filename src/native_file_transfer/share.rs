use std::{
    collections::{BTreeSet, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use serde::Serialize;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const SHARE_SLOT_WAIT: Duration = Duration::from_secs(30);
const SHARE_SLOT_RETRY: Duration = Duration::from_millis(100);

use super::tree::{Outgoing, Root};
#[cfg(any(windows, test))]
use super::{DragFile, DragSelection};
use super::{EndpointAddr, FileError, FileReceipt, FileTaskStatus, NativeFiles, ResourceEndpoint};
use crate::{
    file_transfer::{FileState, TASK_HISTORY},
    native_client::ClientError,
};

/// The source objects behind one picker or drop result.
pub struct OwnedFileSelection(Vec<Root>);

impl OwnedFileSelection {
    pub async fn open(paths: Vec<PathBuf>) -> Result<Self, ClientError> {
        Self::open_cancellable(paths, Arc::new(AtomicBool::new(false))).await
    }

    pub async fn open_cancellable(
        paths: Vec<PathBuf>,
        cancelled: Arc<AtomicBool>,
    ) -> Result<Self, ClientError> {
        if paths.is_empty() {
            return Err(FileError::InvalidFile.into());
        }
        if cancelled.load(Ordering::Relaxed) {
            return Err(FileError::Cancelled.into());
        }
        let roots = tokio::task::spawn_blocking(move || {
            let mut out = Vec::with_capacity(paths.len());
            for path in paths {
                if cancelled.load(Ordering::Relaxed) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "file selection cancelled",
                    ));
                }
                out.push(Root::select_cancellable(path, &cancelled)?);
            }
            Ok(out)
        })
        .await??;
        Ok(Self(roots))
    }

    /// A system share can acknowledge handoff once all source handles are open.
    pub fn source_error(&self) -> Option<&str> {
        self.0
            .iter()
            .find_map(|root| root.source.as_ref().err().map(String::as_str))
    }

    #[cfg(any(windows, test))]
    pub(crate) fn drag_descriptor(&self) -> Result<DragSelection, FileError> {
        let items = self
            .0
            .iter()
            .map(|root| {
                let (tree_entries, preview) =
                    match root.source.as_ref().map_err(|_| FileError::SourceFailed)? {
                        Outgoing::File(_) => (None, None),
                        Outgoing::Directory(tree) => (Some(tree.count()), tree.drag_preview()),
                    };
                Ok(DragFile {
                    id: root.task_id.clone(),
                    name: root.name.clone(),
                    size: root.size,
                    tree_entries,
                    preview,
                })
            })
            .collect::<Result<Vec<_>, FileError>>()?;
        Ok(DragSelection { items })
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|root| root.name.as_str())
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
    pub directory: bool,
    pub outcome: FileShareItemOutcome,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FileShareItemOutcome {
    Queued { waiting_for_slot: bool },
    NotStarted { reason: FileError },
    FailedToStart { reason: FileError },
    InvalidSource { detail: String },
    Task { status: Box<FileTaskStatus> },
}

impl FileShareItemOutcome {
    fn terminal(&self) -> bool {
        match self {
            Self::Queued { .. } => false,
            Self::Task { status } => status.state.terminal(),
            Self::InvalidSource { .. } | Self::NotStarted { .. } | Self::FailedToStart { .. } => {
                true
            }
        }
    }
}

type DropOutcome = Result<FileReceipt, FileError>;

#[derive(Clone)]
pub(crate) struct DropCompletion(tokio::sync::watch::Receiver<Option<DropOutcome>>);

impl DropCompletion {
    pub async fn wait(mut self) -> DropOutcome {
        let result = self
            .0
            .wait_for(Option::is_some)
            .await
            .map_err(|_| FileError::Interrupted)?;
        result.clone().expect("waited for a completed file share")
    }
}

struct FileShare {
    drop: Option<DropResult>,
    id: u64,
    peer: String,
    items: Mutex<Vec<FileShareItem>>,
    cancel_queued: CancellationToken,
}

struct DropResult {
    original_id: String,
    hidden: Mutex<BTreeSet<usize>>,
    sender: tokio::sync::watch::Sender<Option<DropOutcome>>,
}

#[derive(Default)]
pub(super) struct FileShares(Mutex<VecDeque<Arc<FileShare>>>);

impl FileShares {
    fn make_room(groups: &mut VecDeque<Arc<FileShare>>) -> Result<(), FileError> {
        if groups.len() >= TASK_HISTORY {
            let index = groups
                .iter()
                .position(|group| {
                    // A cancelled worker can still hold source handles until it exits.
                    Arc::strong_count(group) == 1
                        && group
                            .items
                            .lock()
                            .unwrap()
                            .iter()
                            .all(|item| item.outcome.terminal())
                })
                .ok_or(FileError::Busy)?;
            groups.remove(index);
        }
        Ok(())
    }

    pub(super) fn remove_task(&self, id: &str) {
        let mut groups = self.0.lock().unwrap();
        if let Some(index) = groups.iter().position(|group| {
            let mut items = group.items.lock().unwrap();
            let Some(index) = items.iter().position(|item| item.task_id == id) else {
                return false;
            };
            if let Some(result) = &group.drop {
                let item = &mut items[index];
                result.hidden.lock().unwrap().insert(item.entry_id);
                // Removing a saved row does not change the result of the
                // accepted drop. An abandoned, unfinished item cannot succeed.
                if matches!(&item.outcome, FileShareItemOutcome::Task { status }
                    if status.state == FileState::Paused && !status.can_check_saved)
                {
                    item.outcome = FileShareItemOutcome::NotStarted {
                        reason: FileError::Cancelled,
                    };
                }
                group.publish_drop_result(&items);
                return false;
            }
            items.remove(index);
            items.is_empty() && Arc::strong_count(group) == 1
        }) {
            groups.remove(index);
        }
    }

    pub(super) fn update_task(&self, status: FileTaskStatus) {
        for group in self.0.lock().unwrap().iter() {
            let mut items = group.items.lock().unwrap();
            if let Some(item) = items.iter_mut().find(|item| item.task_id == status.id) {
                item.outcome = FileShareItemOutcome::Task {
                    status: Box::new(status),
                };
                group.publish_drop_result(&items);
                return;
            }
        }
    }
}

impl NativeFiles {
    pub fn submit_share(
        self: &Arc<Self>,
        resources: Arc<ResourceEndpoint>,
        address: EndpointAddr,
        id: u64,
        selection: OwnedFileSelection,
    ) -> Result<(), FileError> {
        self.run_share(resources, address, id, selection, None)
    }

    pub(crate) fn submit_drop(
        self: &Arc<Self>,
        resources: Arc<ResourceEndpoint>,
        address: EndpointAddr,
        id: u64,
        selection: OwnedFileSelection,
    ) -> Result<DropCompletion, FileError> {
        let (tx, rx) = tokio::sync::watch::channel(None);
        self.run_share(resources, address, id, selection, Some(tx))?;
        Ok(DropCompletion(rx))
    }

    pub(crate) fn drop_completion(&self, peer: &str, id: &str) -> Option<DropCompletion> {
        let groups = self.shares.0.lock().unwrap();
        let result = groups.iter().find_map(|group| {
            group
                .drop
                .as_ref()
                .filter(|result| group.peer == peer && result.original_id == id)
        })?;
        Some(DropCompletion(result.sender.subscribe()))
    }

    fn run_share(
        self: &Arc<Self>,
        resources: Arc<ResourceEndpoint>,
        address: EndpointAddr,
        id: u64,
        selection: OwnedFileSelection,
        drop_result: Option<tokio::sync::watch::Sender<Option<DropOutcome>>>,
    ) -> Result<(), FileError> {
        let mut jobs = self.jobs.lock().unwrap();
        let peer = address.id.to_string();
        self.check_send(&peer)?;
        let mut groups = self.shares.0.lock().unwrap();
        FileShares::make_room(&mut groups)?;
        let group = Arc::new(FileShare {
            cancel_queued: CancellationToken::new(),
            drop: drop_result.map(|sender| DropResult {
                original_id: selection
                    .0
                    .first()
                    .expect("nonempty selection")
                    .task_id
                    .clone(),
                hidden: Default::default(),
                sender,
            }),
            id,
            peer,
            items: Mutex::new(
                selection
                    .0
                    .iter()
                    .enumerate()
                    .map(|(entry_id, file)| FileShareItem {
                        entry_id,
                        task_id: file.task_id.clone(),
                        name: file.name.clone(),
                        size: file.size,
                        directory: matches!(file.source, Ok(Outgoing::Directory(_))),
                        outcome: FileShareItemOutcome::Queued {
                            waiting_for_slot: false,
                        },
                    })
                    .collect(),
            ),
        });
        groups.push_back(group.clone());
        drop(groups);
        let service = self.clone();
        jobs.retain(|job| !job.is_finished());
        jobs.push(tokio::spawn(async move {
            for (entry_id, file) in selection.0.into_iter().enumerate() {
                let _ = group
                    .send_item(
                        &service,
                        &resources,
                        &address,
                        entry_id,
                        file,
                        group.drop.is_some(),
                    )
                    .await;
                group.publish_drop_result(&group.items.lock().unwrap());
            }
        }));
        Ok(())
    }

    pub fn share_status(&self) -> Vec<FileShareStatus> {
        let groups = self.shares.0.lock().unwrap();
        groups
            .iter()
            .filter_map(|group| {
                let state = group.items.lock().unwrap();
                let mut items = state.clone();
                if let Some(drop) = &group.drop {
                    let hidden = drop.hidden.lock().unwrap();
                    items.retain(|item| !hidden.contains(&item.entry_id));
                }
                if items.is_empty() {
                    return None;
                }
                for item in &mut items {
                    if let FileShareItemOutcome::Task { status } = &mut item.outcome
                        && !status.state.terminal()
                        && let Some(current) = self.tasks.status_for(&status.id)
                    {
                        **status = current;
                    }
                }
                Some(FileShareStatus {
                    id: group.id,
                    peer: group.peer.clone(),
                    items,
                })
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
        let mut error = None;
        for item in &mut *group.items.lock().unwrap() {
            match &item.outcome {
                FileShareItemOutcome::Queued { .. } => {
                    item.outcome = FileShareItemOutcome::NotStarted {
                        reason: FileError::Cancelled,
                    };
                    changed = true;
                }
                FileShareItemOutcome::Task { status } if !status.state.terminal() => {
                    match self.tasks.cancel(&status.id) {
                        Ok(cancelled) => changed |= cancelled,
                        Err(reason) => {
                            error.get_or_insert(reason);
                        }
                    }
                }
                _ => (),
            }
        }
        group.cancel_queued.cancel();
        error.map_or(Ok(changed), Err)
    }
}

impl FileShare {
    fn publish_drop_result(&self, items: &[FileShareItem]) {
        let Some(drop) = &self.drop else { return };
        let mut outcome = None;
        for item in items {
            let item_result = match &item.outcome {
                FileShareItemOutcome::Queued { .. } => {
                    drop.sender.send_replace(None);
                    return;
                }
                FileShareItemOutcome::InvalidSource { .. } => Err(FileError::SourceFailed),
                FileShareItemOutcome::FailedToStart { reason }
                | FileShareItemOutcome::NotStarted { reason } => Err(*reason),
                FileShareItemOutcome::Task { status } => match status.state {
                    FileState::Complete => {
                        Ok(status.receipt.clone().expect("complete task has receipt"))
                    }
                    FileState::Paused => Err(FileError::Paused),
                    state if state.active() => {
                        drop.sender.send_replace(None);
                        return;
                    }
                    _ => Err(status.error.unwrap_or(FileError::Interrupted)),
                },
            };
            if outcome.as_ref().is_none_or(Result::is_ok) {
                outcome = Some(item_result);
            }
        }
        drop.sender.send_replace(outcome);
    }

    async fn send_item(
        &self,
        service: &Arc<NativeFiles>,
        resources: &Arc<ResourceEndpoint>,
        address: &EndpointAddr,
        entry_id: usize,
        file: Root,
        selected_destination: bool,
    ) -> Result<FileReceipt, FileError> {
        let source = match file.source {
            Ok(source) => source,
            Err(detail) => {
                let mut items = self.items.lock().unwrap();
                let item = items
                    .iter_mut()
                    .find(|item| item.entry_id == entry_id)
                    .expect("queued share entry");
                if matches!(item.outcome, FileShareItemOutcome::Queued { .. }) {
                    item.outcome = FileShareItemOutcome::InvalidSource { detail };
                }
                return Err(FileError::SourceFailed);
            }
        };
        let task_id = file.task_id;
        let mut task =
            FileTaskStatus::new(task_id, "send", self.peer.clone(), file.name, file.size);
        task.directory = matches!(source, Outgoing::Directory(_));
        let deadline = Instant::now() + SHARE_SLOT_WAIT;
        let cancel = loop {
            {
                // Starting and cancelling an item take the same group lock.
                let mut items = self.items.lock().unwrap();
                let outcome = &mut items
                    .iter_mut()
                    .find(|item| item.entry_id == entry_id)
                    .expect("queued share entry")
                    .outcome;
                let FileShareItemOutcome::Queued { waiting_for_slot } = outcome else {
                    return Err(FileError::Cancelled);
                };
                if *waiting_for_slot && Instant::now() >= deadline {
                    *outcome = FileShareItemOutcome::FailedToStart {
                        reason: FileError::Busy,
                    };
                    return Err(FileError::Busy);
                }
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
                        return Err(reason);
                    }
                }
            }
            // Other groups, incoming transfers and single-file hosts use the
            // same slots. Keep ownership of this source while waiting for one.
            tokio::select! {
                biased;
                _ = self.cancel_queued.cancelled() => return Err(FileError::Cancelled),
                _ = tokio::time::sleep_until(deadline.min(Instant::now() + SHARE_SLOT_RETRY)) => {}
            }
        };
        let result = service
            .send_registered(
                resources.clone(),
                super::journal::Source {
                    address: address.clone(),
                    path: Some(super::journal::StoredPath(file.path)),
                    blake3: None,
                },
                &task,
                source,
                cancel,
                selected_destination,
            )
            .await;
        let mut items = self.items.lock().unwrap();
        let status = service
            .tasks
            .finish_with(&task.id, &result, FileTaskStatus::clone)
            .expect("a running send owns its task slot until it finishes");
        items
            .iter_mut()
            .find(|item| item.entry_id == entry_id)
            .expect("running share entry")
            .outcome = FileShareItemOutcome::Task {
            status: Box::new(status),
        };
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn share(id: u64, outcome: FileShareItemOutcome) -> Arc<FileShare> {
        Arc::new(FileShare {
            drop: None,
            id,
            peer: String::new(),
            cancel_queued: CancellationToken::new(),
            items: Mutex::new(vec![FileShareItem {
                entry_id: 0,
                task_id: id.to_string(),
                name: String::new(),
                size: 0,
                directory: false,
                outcome,
            }]),
        })
    }

    #[test]
    fn share_capacity_requires_a_finished_terminal_group() {
        let mut groups: VecDeque<_> = (0..TASK_HISTORY as u64)
            .map(|id| {
                share(
                    id,
                    FileShareItemOutcome::Queued {
                        waiting_for_slot: true,
                    },
                )
            })
            .collect();
        assert_eq!(FileShares::make_room(&mut groups), Err(FileError::Busy));
        let worker = groups[0].clone();
        worker.items.lock().unwrap()[0].outcome = FileShareItemOutcome::NotStarted {
            reason: FileError::Cancelled,
        };
        assert_eq!(FileShares::make_room(&mut groups), Err(FileError::Busy));
        assert_eq!(groups.len(), TASK_HISTORY);
        drop(worker);
        assert!(FileShares::make_room(&mut groups).is_ok());
        assert_eq!(groups.len(), TASK_HISTORY - 1);
        assert_eq!(groups[0].id, 1);
    }
}

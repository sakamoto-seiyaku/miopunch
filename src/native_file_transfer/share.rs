use std::{
    collections::{BTreeSet, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use serde::Serialize;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const SHARE_SLOT_WAIT: Duration = Duration::from_secs(30);

use super::tree::{Outgoing, Root};
#[cfg(any(windows, test))]
use super::{CompanionSource, DragSelection, DragSource};
use super::{
    DragFile, EndpointAddr, FileError, FileReceipt, FileTaskStatus, NativeFiles, ResourceEndpoint,
    SendSource,
};
use crate::{
    file_transfer::{FileState, ShareBatch, TASK_HISTORY},
    native_client::ClientError,
};

/// The source objects behind one picker or drop result.
pub struct OwnedFileSelection(Vec<SelectedFile>);

struct SelectedFile {
    descriptor: DragFile,
    source: Result<SendSource, String>,
}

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
                let root = Root::select_cancellable(path, &cancelled)?;
                out.push(SelectedFile {
                    descriptor: DragFile {
                        id: root.task_id,
                        name: root.name,
                        size: root.size,
                        tree_entries: match &root.source {
                            Ok(Outgoing::Directory(tree)) => Some(tree.count()),
                            _ => None,
                        },
                        preview: None,
                    },
                    source: root.source.map(|source| SendSource::Local {
                        path: Some(root.path),
                        source,
                    }),
                });
            }
            Ok(out)
        })
        .await??;
        Ok(Self(roots))
    }

    #[cfg(any(windows, test))]
    pub(crate) fn from_companion(selection: DragSelection, reader: Arc<dyn DragSource>) -> Self {
        Self(
            selection
                .items
                .into_iter()
                .enumerate()
                .map(|(index, file)| SelectedFile {
                    source: Ok(SendSource::Companion(CompanionSource {
                        reader: reader.clone(),
                        index,
                        tree_entries: file.tree_entries,
                    })),
                    descriptor: file,
                })
                .collect(),
        )
    }

    /// Each approval owns one source (index zero), unlike a multi-item drag.
    /// Submit the returned selection once, not once per available worker.
    #[cfg(any(windows, test))]
    pub(crate) fn from_companion_share(
        approved: Vec<(DragFile, Arc<dyn DragSource>)>,
    ) -> Result<Self, FileError> {
        if approved.is_empty() || approved.iter().any(|(file, _)| !file.valid()) {
            return Err(FileError::InvalidFile);
        }
        Ok(Self(
            approved
                .into_iter()
                .map(|(descriptor, reader)| SelectedFile {
                    source: Ok(SendSource::Companion(CompanionSource {
                        reader,
                        index: 0,
                        tree_entries: descriptor.tree_entries,
                    })),
                    descriptor,
                })
                .collect(),
        ))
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
                let source = root.source.as_ref().map_err(|_| FileError::SourceFailed)?;
                let mut descriptor = root.descriptor.clone();
                if let SendSource::Local {
                    source: Outgoing::Directory(tree),
                    ..
                } = source
                {
                    descriptor.preview = tree.drag_preview();
                }
                Ok(descriptor)
            })
            .collect::<Result<Vec<_>, FileError>>()?;
        Ok(DragSelection { items })
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|root| root.descriptor.name.as_str())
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
    /// This is a subscription, not ownership of the accepted work. Losing
    /// the request or dropping the waiter never cancels the group.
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
    hidden: Mutex<BTreeSet<usize>>,
    remaining: AtomicUsize,
    revision: Arc<AtomicU64>,
    cancel_queued: CancellationToken,
}

struct DropResult {
    original_id: String,
    sender: tokio::sync::watch::Sender<Option<DropOutcome>>,
}

#[derive(Default)]
pub(super) struct FileShares(Mutex<VecDeque<Arc<FileShare>>>, Arc<AtomicU64>);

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

    pub(super) fn remove_task(&self, mut status: FileTaskStatus) {
        let mut groups = self.0.lock().unwrap();
        for group_index in 0..groups.len() {
            let group = &groups[group_index];
            let mut items = group.items.lock().unwrap();
            let Some(index) = items.iter().position(|item| item.task_id == status.id) else {
                continue;
            };
            let mut hidden = group.hidden.lock().unwrap();
            hidden.insert(index);
            status.retire_share_item(group.drop.is_some());
            items[index].outcome = FileShareItemOutcome::Task {
                status: Box::new(status),
            };
            group.changed();
            if group.drop.is_some() {
                group.publish_drop_result(&items);
            } else if hidden.len() == items.len() && Arc::strong_count(group) == 1 {
                drop(hidden);
                drop(items);
                groups.remove(group_index);
            }
            return;
        }
    }

    pub(super) fn update_task(&self, status: FileTaskStatus) {
        for group in self.0.lock().unwrap().iter() {
            let mut items = group.items.lock().unwrap();
            if let Some(item) = items.iter_mut().find(|item| item.task_id == status.id) {
                // A late worker snapshot must not reanimate an abandoned row.
                if group.hidden.lock().unwrap().contains(&item.entry_id) {
                    return;
                }
                item.outcome = FileShareItemOutcome::Task {
                    status: Box::new(status),
                };
                group.changed();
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
        let batch = ShareBatch::admit(selection.0, |item| {
            (&item.descriptor.id, &item.descriptor.name)
        })?;
        let mut jobs = self.jobs.lock().unwrap();
        let peer = address.id.to_string();
        self.check_send(&peer)?;
        let mut groups = self.shares.0.lock().unwrap();
        let ids: BTreeSet<_> = batch
            .items()
            .iter()
            .map(|item| &item.descriptor.id)
            .collect();
        if groups.iter().any(|group| {
            group.id == id
                || group
                    .items
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|item| ids.contains(&item.task_id))
        }) {
            return Err(FileError::Busy);
        }
        FileShares::make_room(&mut groups)?;
        let group = Arc::new(FileShare {
            cancel_queued: CancellationToken::new(),
            drop: drop_result.map(|sender| DropResult {
                original_id: batch.items()[0].descriptor.id.clone(),
                sender,
            }),
            id,
            peer,
            hidden: Default::default(),
            remaining: AtomicUsize::new(batch.items().len()),
            revision: self.shares.1.clone(),
            items: Mutex::new(
                batch
                    .items()
                    .iter()
                    .enumerate()
                    .map(|(entry_id, file)| FileShareItem {
                        entry_id,
                        task_id: file.descriptor.id.clone(),
                        name: file.descriptor.name.clone(),
                        size: file.descriptor.size,
                        directory: file.descriptor.tree_entries.is_some(),
                        outcome: FileShareItemOutcome::Queued {
                            waiting_for_slot: false,
                        },
                    })
                    .collect(),
            ),
        });
        groups.push_back(group.clone());
        group.changed();
        drop(groups);
        let service = self.clone();
        jobs.retain(|job| !job.is_finished());
        jobs.push(tokio::spawn(async move {
            use futures_util::{StreamExt, stream};
            stream::iter(batch.into_lanes())
                .for_each_concurrent(super::ACTIVE_TASKS, |queue| {
                    let (group, service) = (&group, &service);
                    let (resources, address) = (&resources, &address);
                    async move {
                        for (entry_id, file) in queue {
                            let _ = group
                                .send_item(
                                    service,
                                    resources,
                                    address,
                                    entry_id,
                                    file,
                                    group.drop.is_some(),
                                )
                                .await;
                            group.changed();
                            if group.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
                                group.publish_drop_result(&group.items.lock().unwrap());
                            }
                            tokio::task::yield_now().await;
                        }
                    }
                })
                .await;
        }));
        Ok(())
    }

    /// Capture before projecting; an unchanged pair permits snapshot reuse.
    pub(crate) fn share_revision(&self) -> (u64, u64) {
        (self.shares.1.load(Ordering::Acquire), self.tasks.revision())
    }

    pub fn share_status(&self) -> Vec<FileShareStatus> {
        let groups = self.shares.0.lock().unwrap();
        groups
            .iter()
            .filter_map(|group| {
                let state = group.items.lock().unwrap();
                let hidden = group.hidden.lock().unwrap();
                let mut items: Vec<_> = state
                    .iter()
                    .filter(|item| !hidden.contains(&item.entry_id))
                    .cloned()
                    .collect();
                drop(hidden);
                drop(state);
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
        group.changed();
        error.map_or(Ok(changed), Err)
    }
}

impl FileShare {
    fn changed(&self) {
        self.revision.fetch_add(1, Ordering::Release);
    }

    fn publish_drop_result(&self, items: &[FileShareItem]) {
        let Some(drop) = &self.drop else { return };
        if self.remaining.load(Ordering::Acquire) != 0 {
            return;
        }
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
        // A late query subscribes to the same receipt. Retiring a visible
        // task must not publish a second completion for the original drop.
        drop.sender.send_if_modified(|previous| {
            if *previous == outcome {
                return false;
            }
            *previous = outcome;
            true
        });
    }

    async fn send_item(
        &self,
        service: &Arc<NativeFiles>,
        resources: &Arc<ResourceEndpoint>,
        address: &EndpointAddr,
        entry_id: usize,
        file: SelectedFile,
        selected_destination: bool,
    ) -> Result<FileReceipt, FileError> {
        let source = match file.source {
            Ok(source) => source,
            Err(detail) => {
                let mut items = self.items.lock().unwrap();
                let item = &mut items[entry_id];
                if matches!(item.outcome, FileShareItemOutcome::Queued { .. }) {
                    item.outcome = FileShareItemOutcome::InvalidSource { detail };
                }
                return Err(FileError::SourceFailed);
            }
        };
        let descriptor = file.descriptor;
        let mut task = FileTaskStatus::new(
            descriptor.id,
            "send",
            self.peer.clone(),
            descriptor.name,
            descriptor.size,
        );
        task.directory = descriptor.tree_entries.is_some();
        let deadline = Instant::now() + SHARE_SLOT_WAIT;
        let cancel = loop {
            {
                // Starting and cancelling an item take the same group lock.
                let mut items = self.items.lock().unwrap();
                let outcome = &mut items[entry_id].outcome;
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
                        self.changed();
                        break cancel;
                    }
                    Err(FileError::Busy) => {
                        *waiting_for_slot = true;
                        self.changed();
                    }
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
                _ = tokio::time::sleep_until(deadline) => {}
                _ = service.tasks.wait_for_slot(&task.id) => {}
            }
        };
        let result = service
            .send_registered(
                resources.clone(),
                address.clone(),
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
        items[entry_id].outcome = FileShareItemOutcome::Task {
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
            remaining: Default::default(),
            revision: Default::default(),
            hidden: Default::default(),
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
    fn suffix_variants_share_a_queue() {
        let files = ["Report (2) (3).PDF", "report.pdf", "other.pdf"]
            .map(|name| (NativeFiles::new_task_id(), name));
        let lanes = ShareBatch::admit(Vec::from(files), |(id, name)| (id.as_str(), *name))
            .unwrap()
            .into_lanes();
        assert_eq!(lanes.len(), 2);
        assert_eq!((lanes[0][0].0, lanes[0][1].0, lanes[1][0].0), (0, 1, 2));
    }

    #[test]
    fn abandoned_rows_retire_but_live_pauses_block_eviction() {
        let shares = FileShares::default();
        let mut paused = Vec::new();
        for index in 0..TASK_HISTORY as u64 {
            let id = index.to_string();
            let mut task = FileTaskStatus::new(id, "send", String::new(), "a".into(), 1);
            task.state = FileState::Paused;
            paused.push(task.clone());
            let group = share(
                index,
                FileShareItemOutcome::Task {
                    status: Box::new(task),
                },
            );
            let mut sibling = FileTaskStatus::new(
                format!("sibling-{index}"),
                "send",
                String::new(),
                "b".into(),
                1,
            );
            sibling.state = FileState::Complete;
            group.items.lock().unwrap().push(FileShareItem {
                entry_id: 1,
                task_id: sibling.id.clone(),
                name: sibling.name.clone(),
                size: 1,
                directory: false,
                outcome: FileShareItemOutcome::Task {
                    status: Box::new(sibling),
                },
            });
            shares.0.lock().unwrap().push_back(group);
        }
        assert_eq!(
            FileShares::make_room(&mut shares.0.lock().unwrap()),
            Err(FileError::Busy)
        );
        for status in paused {
            shares.remove_task(status);
        }
        let mut groups = shares.0.lock().unwrap();
        assert_eq!(groups.len(), TASK_HISTORY);
        assert!(groups.iter().all(|group| {
            group
                .items
                .lock()
                .unwrap()
                .iter()
                .all(|item| item.outcome.terminal())
        }));
        FileShares::make_room(&mut groups).unwrap();
        assert_eq!(groups[0].id, 1);
    }

    #[tokio::test]
    async fn losing_the_initial_drop_waiter_does_not_consume_the_result() {
        let (sender, receiver) = tokio::sync::watch::channel(None);
        let mut group = share(
            7,
            FileShareItemOutcome::Queued {
                waiting_for_slot: false,
            },
        );
        Arc::get_mut(&mut group).unwrap().drop = Some(DropResult {
            original_id: "7".into(),
            sender,
        });
        let initial = DropCompletion(receiver);
        drop(initial);
        let receipt = FileReceipt {
            id: "7".into(),
            size: 1,
            sha256: "00".repeat(32),
            saved_name: "a".into(),
        };
        let mut status = FileTaskStatus::new("7".into(), "send", String::new(), "a".into(), 1);
        status.state = FileState::Complete;
        status.receipt = Some(receipt.clone());
        let shares = FileShares::default();
        shares.0.lock().unwrap().push_back(group.clone());
        // Retirement can run before the resume worker updates the group.
        shares.remove_task(status.clone());
        let observer = group.drop.as_ref().unwrap().sender.subscribe();
        shares.update_task(status);
        group.publish_drop_result(&group.items.lock().unwrap());
        assert!(!observer.has_changed().unwrap());
        let later = DropCompletion(observer);
        assert_eq!(later.wait().await, Ok(receipt));
        assert!(!group.cancel_queued.is_cancelled());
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

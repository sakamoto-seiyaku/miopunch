//! Owns the draft that can be submitted to the current file host.
use super::{
    ClientError, NodeBackend, Snapshot, UserControlRequest, UserControlResponse, rpc, shares,
};
use crate::node::runtime::spawn_selection_scan;
use miocube_native::native_client::OwnedFileSelection;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
    },
};
use tokio::{sync::mpsc::UnboundedSender, task::JoinHandle};

type Receipt = Sender<Result<(), String>>;

enum FileSelection {
    Opened(OwnedFileSelection),
    Paths(Vec<PathBuf>),
}

struct Request {
    paths: Vec<PathBuf>,
    receipt: Option<Receipt>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct SelectionDone(u64);

struct Scan {
    id: SelectionDone,
    cancel: Arc<AtomicBool>,
    task: JoinHandle<Result<OwnedFileSelection, ClientError>>,
    receipt: Option<Receipt>,
}

pub(crate) enum SelectionCommit {
    Ui,
    Explorer,
}

impl SelectionCommit {
    pub(in crate::node) fn publish(self, state: &mut Snapshot) {
        #[cfg(windows)]
        if matches!(self, Self::Explorer) {
            state.external_share += 1;
        }
        state.last_error = None;
    }
}

// Conn #4 checks this same flag at both insertion and consumption.
// Keep it live through the submit RPC, including on the resume path.
#[cfg(windows)]
#[derive(Default)]
pub(in crate::node) struct ShareApproval(pub(super) Arc<AtomicBool>);

#[cfg(windows)]
impl Drop for ShareApproval {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[cfg(all(windows, test))]
#[test]
fn unused_approval_expires_when_its_owner_is_dropped() {
    let approval = ShareApproval::default();
    let cancelled = approval.0.clone();
    assert!(!cancelled.load(Ordering::Acquire));
    drop(approval);
    assert!(cancelled.load(Ordering::Acquire));
}

#[cfg(windows)]
struct Preparation {
    id: u64,
    peer: String,
    approval: ShareApproval,
    task: JoinHandle<std::io::Result<()>>,
}

pub(crate) struct FileController {
    #[cfg(windows)]
    preparation: Option<Preparation>,
    selection: Option<(shares::SelectionRef, FileSelection)>,
    next_selection: u64,
    rates: shares::RateTracker,
    completed: UnboundedSender<SelectionDone>,
    generation: u64,
    active: Option<Scan>,
    queued: Option<Request>,
}

impl FileController {
    pub(crate) fn new(completed: UnboundedSender<SelectionDone>) -> Self {
        Self {
            #[cfg(windows)]
            preparation: None,
            selection: None,
            next_selection: 0,
            rates: Default::default(),
            completed,
            generation: 0,
            active: None,
            queued: None,
        }
    }

    pub(crate) fn selected(&self) -> Option<&shares::SelectionRef> {
        self.selection.as_ref().map(|(selected, _)| selected)
    }

    pub(super) fn select_ui(
        &mut self,
        host: &NodeBackend<'_>,
        paths: Vec<PathBuf>,
    ) -> Result<(), ClientError> {
        self.select(
            host,
            Request {
                paths,
                receipt: None,
            },
        )
        .map(|_| ())
    }

    pub(crate) fn select_external(
        &mut self,
        host: Result<NodeBackend<'_>, ClientError>,
        paths: Vec<PathBuf>,
        receipt: Receipt,
    ) -> Result<Option<SelectionCommit>, ClientError> {
        let host = host.map_err(|error| {
            let _ = receipt.send(Err(error.to_string()));
            error
        })?;
        self.select(
            &host,
            Request {
                paths,
                receipt: Some(receipt),
            },
        )
    }

    fn select(
        &mut self,
        host: &NodeBackend<'_>,
        request: Request,
    ) -> Result<Option<SelectionCommit>, ClientError> {
        match host {
            NodeBackend::Standalone(_) => {
                self.cancel_scans();
                if request.receipt.is_none() {
                    self.selection = None;
                }
                if self.active.is_some() {
                    self.queued = Some(request);
                } else {
                    self.start(request);
                }
                Ok(None)
            }
            NodeBackend::Service(_) => {
                // Explorer removes its activation copies after acknowledgement.
                // Conn #4 needs persistent paths until the user chooses a peer.
                let temporary = request.receipt.is_some()
                    && std::env::var_os("LOCALAPPDATA").is_some_and(|local| {
                        let directory = PathBuf::from(local).join("MioCube").join("ShareSources");
                        request
                            .paths
                            .iter()
                            .any(|path| path.starts_with(&directory))
                    });
                let files = if temporary {
                    Err("请先将临时分享文件保存到本机，再通过 MioCube 分享。".into())
                } else {
                    Ok(FileSelection::Paths(request.paths))
                };
                let commit = self.commit(files, request.receipt)?;
                self.cancel_scans();
                Ok(Some(commit))
            }
        }
    }

    fn start(&mut self, request: Request) {
        self.generation += 1;
        let id = SelectionDone(self.generation);
        let cancel = Arc::new(AtomicBool::new(false));
        let task = spawn_selection_scan(id, request.paths, cancel.clone(), self.completed.clone());
        self.active = Some(Scan {
            id,
            cancel,
            task,
            receipt: request.receipt,
        });
    }

    fn cancel_scans(&mut self) {
        #[cfg(windows)]
        if let Some(job) = self.preparation.take() {
            job.task.abort();
        }
        let superseded = "系统分享已被新选择替换，请重新确认。";
        if let Some(scan) = &mut self.active {
            scan.cancel.store(true, Ordering::Release);
            if let Some(receipt) = scan.receipt.take() {
                let _ = receipt.send(Err(superseded.into()));
            }
        }
        if let Some(request) = self.queued.take()
            && let Some(receipt) = request.receipt
        {
            let _ = receipt.send(Err(superseded.into()));
        }
    }

    pub(crate) async fn finish_scan(
        &mut self,
        done: SelectionDone,
    ) -> Result<Option<SelectionCommit>, ClientError> {
        if self.active.as_ref().map(|scan| scan.id) != Some(done) {
            return Ok(None);
        }
        let scan = self.active.take().expect("matched active scan");
        let result = scan.task.await;
        if scan.cancel.load(Ordering::Acquire) {
            drop(result);
            if let Some(next) = self.queued.take() {
                self.start(next);
            }
            return Ok(None);
        }
        let files = result
            .map_err(ClientError::from)
            .and_then(|result| result)
            .and_then(|files| {
                if scan.receipt.is_some()
                    && let Some(error) = files.source_error()
                {
                    return Err(error.to_owned().into());
                }
                Ok(FileSelection::Opened(files))
            });
        self.commit(files, scan.receipt).map(Some)
    }

    fn commit(
        &mut self,
        files: Result<FileSelection, ClientError>,
        receipt: Option<Receipt>,
    ) -> Result<SelectionCommit, ClientError> {
        let origin = if let Some(receipt) = receipt {
            let answer = files.as_ref().map(|_| ()).map_err(ToString::to_string);
            if receipt.send(answer).is_err() && files.is_ok() {
                return Err("系统分享已结束，请重新选择文件。".into());
            }
            SelectionCommit::Explorer
        } else {
            SelectionCommit::Ui
        };
        let files = files?;
        let names = match &files {
            FileSelection::Opened(files) => files.names().map(str::to_owned).collect(),
            FileSelection::Paths(paths) => paths
                .iter()
                .map(|path| {
                    path.file_name()
                        .unwrap_or(path.as_os_str())
                        .to_string_lossy()
                        .into_owned()
                })
                .collect(),
        };
        self.next_selection += 1;
        self.selection = Some((
            shares::SelectionRef {
                id: self.next_selection,
                names,
            },
            files,
        ));
        Ok(origin)
    }

    pub(super) fn clear(&mut self, id: u64) {
        self.cancel_scans();
        if self.selected().is_some_and(|selected| selected.id == id) {
            self.selection = None;
        }
    }

    pub(super) fn invalidate_owner(&mut self) {
        self.cancel_scans();
        self.selection = None;
    }

    pub(crate) async fn shutdown(&mut self) {
        self.cancel_scans();
        self.selection = None;
        if let Some(scan) = self.active.take() {
            let _ = scan.task.await;
        }
    }

    pub(super) async fn submit(
        &mut self,
        host: &NodeBackend<'_>,
        id: u64,
        peer: String,
    ) -> Result<(), ClientError> {
        let selection = self
            .selection
            .as_ref()
            .filter(|(selected, _)| selected.id == id);
        match (host, selection) {
            (NodeBackend::Standalone(client), Some((_, FileSelection::Opened(_)))) => {
                let peer = peer.parse()?;
                if !client.file_targets().await?.contains(&peer) {
                    return Err("该设备当前不可接收文件。".into());
                }
                let Some((_, FileSelection::Opened(files))) = self.selection.take() else {
                    unreachable!("checked opened selection");
                };
                client.submit_share(peer, files).await?;
            }
            (NodeBackend::Service(_), Some((_, FileSelection::Paths(paths)))) => {
                #[cfg(windows)]
                {
                    use miocube_native::windows_service::collab_files::CompanionFileDataClient;
                    if self.preparation.is_some() {
                        return Err("正在准备分享，请稍候。".into());
                    }
                    let approval = ShareApproval::default();
                    let task = tokio::spawn(
                        CompanionFileDataClient::authorize_windows_companion_share_paths_async(
                            peer.clone(),
                            paths.clone(),
                            approval.0.clone(),
                        ),
                    );
                    self.preparation = Some(Preparation {
                        id,
                        peer,
                        approval,
                        task,
                    });
                }
                #[cfg(not(windows))]
                {
                    let _ = paths;
                    self.submit_prepared(host, id, peer).await?;
                }
            }
            _ => return Err("请重新选择文件。".into()),
        }
        Ok(())
    }

    // A JoinHandle can be polled repeatedly alongside the command inbox.
    // Taking the preparation only after readiness keeps select! cancel-safe.
    #[cfg(windows)]
    pub(in crate::node) async fn prepared(
        &mut self,
    ) -> Result<(u64, String, ShareApproval), ClientError> {
        let Some(job) = &mut self.preparation else {
            return std::future::pending().await;
        };
        let result = (&mut job.task).await;
        let job = self.preparation.take().expect("completed preparation");
        result??;
        Ok((job.id, job.peer, job.approval))
    }

    pub(super) async fn submit_prepared(
        &mut self,
        host: &NodeBackend<'_>,
        id: u64,
        peer: String,
    ) -> Result<(), ClientError> {
        let (NodeBackend::Service(control), Some((selected, FileSelection::Paths(paths)))) =
            (host, &self.selection)
        else {
            return Err("请重新选择文件。".into());
        };
        if selected.id != id {
            return Err("请重新选择文件。".into());
        }
        // This is one admission, not a series of per-path starts. Only
        // the batch acknowledgement consumes this exact draft.
        let result = rpc(
            *control,
            UserControlRequest::SubmitFileShare {
                peer,
                paths: paths.clone(),
            },
        )
        .await?;
        if !matches!(result, UserControlResponse::Ok) {
            return Err("未确认整批分享是否受理，请先检查文件任务。".into());
        }
        self.selection = None;
        Ok(())
    }

    pub(super) fn snapshot(&mut self, inventory: shares::Inventory) -> shares::Snapshot {
        let selection = self.selected().cloned();
        self.rates.snapshot(selection, inventory)
    }
}

impl Drop for FileController {
    fn drop(&mut self) {
        self.cancel_scans();
    }
}

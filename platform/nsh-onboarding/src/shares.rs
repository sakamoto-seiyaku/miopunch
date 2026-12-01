use std::path::PathBuf;

use miopunch_native_probe::{
    file_transfer::{FileError, FileState, FileTaskStatus},
    native_client::{
        ClientError, FileReceiveFolder, FileSelection, FileShareItemOutcome, FileShareStatus, NativeClient,
        OwnedFileSelection,
    },
};
use nsh_core::{element, file_dialog::OpenDialog, prelude::*};
use tokio::sync::oneshot;

use crate::{
    Ui, control, file_picker, node::Device, peer_label, shell_path,
    windows_share::IncomingSelection,
};

#[derive(Clone, PartialEq)]
pub(crate) struct SelectionRef {
    id: u64,
    names: Vec<String>,
}

#[derive(Clone, Default, PartialEq)]
pub(crate) struct Snapshot {
    selection: Option<SelectionRef>,
    targets: Vec<String>,
    receiving: bool,
    shares: Vec<FileShareStatus>,
    receive_folder: Option<Result<(FileReceiveFolder, PathBuf), String>>,
    tasks: Vec<FileTaskStatus>,
}

pub(crate) enum Action {
    Select(Vec<PathBuf>),
    Clear(u64),
    Submit { selection: u64, peer: String },
    CancelShare(u64),
    Receive(bool),
    SetReceiveFolder(FileReceiveFolder),
    SavedPath {
        task: String,
        reply: oneshot::Sender<Result<PathBuf, ClientError>>,
    },
    Cancel(String),
    Abandon(String),
    ClearPartial(String),
    CheckResult(String),
    Continue { task: String, source: Option<PathBuf> },
    Decide {
        task: String,
        approve: bool,
    },
}

#[derive(Default)]
pub(crate) struct Controller {
    selection: Option<(SelectionRef, OwnedFileSelection)>,
    next_selection: u64,
}

impl Controller {
    pub(crate) async fn perform(
        &mut self,
        client: &NativeClient,
        action: Action,
    ) -> Result<(), ClientError> {
        match action {
            Action::Select(paths) => {
                self.selection = None;
                self.set_selection(OwnedFileSelection::open(paths).await?);
            }
            Action::Clear(id) => {
                if self
                    .selection
                    .as_ref()
                    .is_some_and(|(selection, _)| selection.id == id)
                {
                    self.selection = None;
                }
            }
            Action::Submit { selection, peer } => {
                self.submit_share(client, selection, &peer).await?;
            }
            Action::CancelShare(group) => {
                client.cancel_file_share(group)?;
            }
            Action::Receive(true) => client
                .enable_preferred_files()
                .await
                .map_err(|error| format!("无法开启文件接收：{error}"))?,
            Action::Receive(false) => client.disable_files().await?,
            Action::SetReceiveFolder(folder) => {
                client
                    .set_file_receive_folder(folder)
                    .await
                    .map_err(|error| format!("接收目录未更改：{error}"))?;
            }
            Action::SavedPath { task, reply } => {
                let _ = reply.send(client.saved_file_path(&task).await);
            }
            Action::Cancel(task) => {
                client.cancel_file(&task)?;
            }
            Action::Abandon(task) => client.abandon_file(&task)?,
            Action::ClearPartial(task) => client.clear_file_partial(&task).await?,
            Action::CheckResult(task) => client.check_file_result(&task).await?,
            Action::Continue { task, source } => {
                match source {
                    Some(path) => client.continue_file_from_path(&task, path).await?,
                    None => client.continue_file(&task).await?,
                }
            }
            Action::Decide { task, approve } => {
                if approve {
                    client.approve_file(&task)?;
                } else {
                    client.reject_file(&task)?;
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn select_external(
        &mut self,
        selection: IncomingSelection,
    ) -> Result<(), ClientError> {
        let files = OwnedFileSelection::open(selection.paths).await?;
        if let Some(error) = files.source_error() {
            return Err(error.to_owned().into());
        }
        self.set_selection(files);
        Ok(())
    }

    fn set_selection(&mut self, files: OwnedFileSelection) {
        self.next_selection += 1;
        self.selection = Some((
            SelectionRef {
                id: self.next_selection,
                names: files.names().map(str::to_owned).collect(),
            },
            files,
        ));
    }

    pub(crate) fn clear_selection(&mut self) {
        self.selection = None;
    }

    async fn submit_share(
        &mut self,
        client: &NativeClient,
        id: u64,
        peer: &str,
    ) -> Result<u64, ClientError> {
        let peer = peer.parse()?;
        // Re-check the device is an eligible member and the selection still
        // refers to the same opened objects before taking ownership of them.
        if !client.file_targets().await?.contains(&peer) {
            return Err("该设备当前不可接收文件。".into());
        }
        if self
            .selection
            .as_ref()
            .is_none_or(|(selection, _)| selection.id != id)
        {
            return Err("请重新选择文件。".into());
        }
        let (_, files) = self.selection.take().expect("current share selection");
        client.submit_share(peer, files).await
    }

    pub(crate) async fn snapshot(&self, client: &NativeClient) -> Snapshot {
        let mut targets: Vec<_> = client
            .file_targets()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|peer| peer.to_string())
            .collect();
        targets.sort_unstable();
        let shares = client.file_shares();
        let grouped: std::collections::BTreeSet<_> = shares
            .iter()
            .flat_map(|share| share.items.iter().map(|item| item.task_id.as_str()))
            .collect();
        let tasks = client
            .file_tasks()
            .into_iter()
            .filter(|task| task.direction == "receive" || !grouped.contains(task.id.as_str()))
            .collect();
        Snapshot {
            selection: self
                .selection
                .as_ref()
                .map(|(selection, _)| selection.clone()),
            targets,
            receiving: client.files_enabled(),
            receive_folder: Some(
                client
                    .file_receive_folder()
                    .map_err(|error| error.to_string()),
            ),
            shares,
            tasks,
        }
    }
}

pub(crate) fn accept_drop(ui: Ui, event: &element::FileDropEvent) {
    if event.uris.is_empty() {
        return;
    }
    match event
        .uris
        .iter()
        .map(|uri| FileSelection::path_from_drop(uri))
        .collect()
    {
        Some(paths) => ui.send(crate::node::Action::Files(Action::Select(paths))),
        None => ui.message.set("无法读取拖入的文件。".into()),
    }
}

pub(crate) fn panel(ui: Ui, snapshot: Snapshot, devices: &[Device]) -> AnyElement {
    let send = move |action| ui.send(crate::node::Action::Files(action));
    let receiving = snapshot.receiving;
    let mut section = view().gap_3();
    if let Some(folder) = snapshot.receive_folder {
        let (location, chosen) = match folder {
            Ok((folder, path)) => {
                let (label, chosen) = match folder {
                    FileReceiveFolder::SystemDownloads => ("系统下载目录", false),
                    FileReceiveFolder::ChosenDirectory(_) => ("接收目录", true),
                };
                (format!("{label} · {}", shell_path(&path).display()), chosen)
            }
            Err(error) => (format!("无法读取接收目录，请选择文件夹。{error}"), true),
        };
        section = section.child(text(location));
        if chosen {
            section = section.child(control("使用系统下载目录", move || {
                send(Action::SetReceiveFolder(FileReceiveFolder::SystemDownloads))
            }));
        }
    }
    section = section
        .child(file_picker::button(
            "选择接收文件夹…",
            OpenDialog::folders().title("选择接收文件夹"),
            ui.owner,
            move |paths| match <[PathBuf; 1]>::try_from(paths) {
                Ok([path]) => send(Action::SetReceiveFolder(FileReceiveFolder::ChosenDirectory(
                    path,
                ))),
                Err(_) => ui.message.set("请选择一个接收文件夹。".into()),
            },
            move |error| ui.message.set(format!("无法打开文件夹选择窗口：{error}")),
        ))
        .child(control(
            if receiving {
                "关闭文件接收"
            } else {
                "开启文件接收"
            },
            move || {
                send(Action::Receive(!receiving));
            },
        ))
        .child(
            view()
                .gap_2()
                .p_4()
                .rounded(px(8.0))
                .bg(move || nsh_base::theme().muted)
                .child(text("将文件或文件夹拖到这里"))
                .child(file_picker::button(
                    "选择文件夹…",
                    OpenDialog::folders().multiple(true),
                    ui.owner,
                    move |paths| send(Action::Select(paths)),
                    move |error| ui.message.set(format!("无法打开文件夹选择窗口：{error}")),
                ))
                .child(file_picker::button(
                    "选择文件…",
                    OpenDialog::files().multiple(true),
                    ui.owner,
                    move |paths| send(Action::Select(paths)),
                    move |error| ui.message.set(format!("无法打开文件选择窗口：{error}")),
                )),
        );
    if let Some(selection) = snapshot.selection {
        let id = selection.id;
        for name in selection.names {
            section = section.child(text(name));
        }
        section = section.child(control("取消选择", move || send(Action::Clear(id))));
        if snapshot.targets.is_empty() {
            section = section.child(text("没有可接收文件的设备。"));
        }
        for peer in snapshot.targets {
            section = section.child(control(
                format!("发送给 {}", peer_label(devices, &peer)),
                move || {
                    send(Action::Submit {
                        selection: id,
                        peer: peer.clone(),
                    });
                },
            ));
        }
    }
    for group in snapshot.shares.iter().rev() {
        section = section.child(share_group(ui, group, peer_label(devices, &group.peer), send));
    }
    for task in snapshot.tasks.into_iter().rev() {
        let state = task_state(task.state);
        let peer = peer_label(devices, &task.peer);
        let direction = if task.direction == "receive" {
            "来自设备"
        } else {
            "发给设备"
        };
        let name = task
            .receipt
            .as_ref()
            .map_or(&task.name, |receipt| &receipt.saved_name);
        let mut row = view()
            .p_3()
            .gap_2()
            .rounded(px(8.0))
            .bg(move || nsh_base::theme().muted)
            .child(text(format!("{name} · {direction} {peer}")))
            .child(text(format!(
                "{state} · {} / {} 字节",
                task.bytes, task.size
            )));
        if let Some(error) = task_error(&task) {
            row = row.child(text(error));
        }
        if task.resumed_bytes > 0 {
            row = row.child(text(format!("续传 · 已保留 {} 字节", task.resumed_bytes)));
        }
        if let Some(path) = task.saved_receive_path() {
            let location = shell_path(path).display().to_string();
            let label = if task.directory { "打开文件夹" } else { "打开文件" };
            let id = task.id.clone();
            row = row
                .child(text(location))
                .child(control(label, move || {
                    open_saved_file(ui, id.clone())
                }));
        } else if task.state == FileState::AwaitingApproval && task.direction == "receive" {
            let approval = task.id.clone();
            let rejection = task.id.clone();
            row = row
                .child(control("接收文件", move || {
                    send(Action::Decide {
                        task: approval.clone(),
                        approve: true,
                    })
                }))
                .child(control("拒绝文件", move || {
                    send(Action::Decide {
                        task: rejection.clone(),
                        approve: false,
                    })
                }));
        } else if task.state.active() && task.state != FileState::Cancelling {
            let id = task.id.clone();
            row = row.child(control("取消传输", move || {
                send(Action::Cancel(id.clone()))
            }));
        }
        section = section.child(row.child(retained_task_actions(ui, &task, send)));
    }
    section.into_element()
}

fn share_group(
    ui: Ui,
    group: &FileShareStatus,
    peer: String,
    send: impl Fn(Action) + Copy + 'static,
) -> AnyElement {
    let id = group.id;
    let (mut saved, mut can_cancel) = (0, false);
    let mut items = view().gap_2();
    for item in &group.items {
        let mut name = item.name.clone();
        let (state, error) = match &item.outcome {
            FileShareItemOutcome::Queued { waiting_for_slot } => {
                can_cancel = true;
                let label = if *waiting_for_slot {
                    "等待传输位置"
                } else {
                    "等待发送"
                };
                (label.into(), None)
            }
            FileShareItemOutcome::InvalidSource { detail } => {
                (format!("无法读取 · {detail}"), None)
            }
            FileShareItemOutcome::NotStarted { .. } => ("已取消 · 未开始".into(), None),
            FileShareItemOutcome::FailedToStart { reason } => {
                ("发送失败 · 未开始".into(), Some(reason.to_string()))
            }
            FileShareItemOutcome::Task { status } => {
                if let Some(receipt) = &status.receipt {
                    saved += 1;
                    if receipt.saved_name != name {
                        name = format!("{name} → {}", receipt.saved_name);
                    }
                }
                can_cancel |= status.state.active() && status.state != FileState::Cancelling;
                (
                    format!(
                        "{} · {} / {} 字节",
                        task_state(status.state),
                        status.bytes,
                        status.size
                    ),
                    task_error(status),
                )
            }
        };
        let mut row = view().gap_1().child(text(name)).child(text(state));
        if let FileShareItemOutcome::Task { status } = &item.outcome
            && status.resumed_bytes > 0
        {
            row = row.child(text(format!("续传 · 已保留 {} 字节", status.resumed_bytes)));
        }
        if let Some(error) = error {
            row = row.child(text(error));
        }
        if let FileShareItemOutcome::Task { status } = &item.outcome {
            row = row.child(retained_task_actions(ui, status, send));
        }
        items = items.child(row);
    }
    let mut section = view()
        .p_3()
        .gap_2()
        .rounded(px(8.0))
        .bg(move || nsh_base::theme().muted)
        .child(text(format!(
            "发给设备 {peer} · 已保存 {saved} / {} {}",
            group.items.len(),
            if group.items.iter().any(|i| i.directory) {
                "项"
            } else {
                "个文件"
            }
        )))
        .child(items);
    if can_cancel {
        section = section.child(control("取消这次发送", move || {
            send(Action::CancelShare(id))
        }));
    }
    section.into_element()
}

fn task_state(state: FileState) -> &'static str {
    match state {
        FileState::AwaitingApproval => "等待批准",
        FileState::Preparing => "准备中",
        FileState::Transferring => "传输中",
        FileState::Interrupted => "正在续传",
        FileState::Paused => "已暂停",
        FileState::Saving => "正在保存",
        FileState::CheckingResult => "正在核对发送结果",
        FileState::NotSent => "未发送",
        FileState::ResultUnconfirmed => "发送结果未确认",
        FileState::Cancelling => "正在取消",
        FileState::Complete => "已保存",
        FileState::Failed => "失败",
        FileState::Cancelled => "已取消",
    }
}

fn task_error(task: &FileTaskStatus) -> Option<String> {
    match task.error? {
        FileError::ResultUnconfirmed if task.state == FileState::Paused => Some("接收端可能已保存，请核查原任务的结果。".into()),
        FileError::NotSent | FileError::ResultUnconfirmed => None,
        FileError::SaveFailed => Some("保存失败".into()),
        FileError::SourceFailed if task.state == FileState::Paused => Some("无法读取原文件，请重新选择。".into()),
        FileError::IntegrityMismatch if task.state == FileState::Paused => Some("内容与原文件不一致，请重新选择。".into()),
        FileError::Interrupted if task.state == FileState::Paused => Some("暂时联系不到接收设备。".into()),
        FileError::RestartRequired => Some("接收端已清理半文件。请从头发送。".into()),
        FileError::UnknownTask if task.state == FileState::Paused => Some("接收端无法核对原任务。".into()),
        FileError::Busy if task.state == FileState::Paused => Some("传输位置已满，请稍后继续。".into()),
        FileError::Rejected if task.state == FileState::NotSent => Some("没有发送权限".into()),
        FileError::AccessRevoked => Some("文件访问权限已撤销".into()),
        FileError::ServiceDisabled => Some("文件服务已关闭".into()),
        error => Some(error.to_string()),
    }
}

fn retained_task_actions(ui: Ui, task: &FileTaskStatus, send: impl Fn(Action) + Copy + 'static) -> AnyElement {
    let id = task.id.clone();
    let mut actions = view().gap_1();
    if task.direction == "receive" && task.state == FileState::Paused {
        actions = actions.child(control("清理半文件", move || send(Action::ClearPartial(id.clone()))));
    } else if task.direction == "send" {
        if task.can_check_saved && matches!(task.state, FileState::Paused | FileState::ResultUnconfirmed) {
            let original = id.clone();
            actions = actions.child(control("核查保存结果", move || send(Action::CheckResult(original.clone()))));
        } else if task.state == FileState::Paused && task.error != Some(FileError::RestartRequired) {
            actions = actions.child(continue_file(ui, task, send));
            if matches!(task.error, Some(FileError::SourceFailed | FileError::IntegrityMismatch)) {
                let original = id.clone();
                actions = actions.child(control("核对原任务", move || send(Action::CheckResult(original.clone()))));
            }
        }
        let label = match task.state {
            FileState::Paused | FileState::ResultUnconfirmed => Some("放弃"),
            FileState::Complete => Some("移除记录"),
            _ => None,
        };
        if let Some(label) = label {
            actions = actions.child(control(label, move || send(Action::Abandon(id.clone()))));
        }
    }
    actions.into_element()
}

fn continue_file(ui: Ui, task: &FileTaskStatus, send: impl Fn(Action) + Copy + 'static) -> AnyElement {
    let id = task.id.clone();
    if matches!(task.error, Some(FileError::SourceFailed | FileError::IntegrityMismatch)) {
        let dialog = if task.directory { OpenDialog::folders() } else { OpenDialog::files() };
        return file_picker::button(
            "重新选择源文件…",
            dialog,
            ui.owner,
            move |paths| {
                if let Ok([path]) = <[PathBuf; 1]>::try_from(paths) {
                    send(Action::Continue { task: id.clone(), source: Some(path) });
                }
            },
            move |error| ui.message.set(format!("无法打开文件选择窗口：{error}")),
        );
    }
    control("继续", move || send(Action::Continue { task: id.clone(), source: None }))
}

fn open_saved_file(ui: Ui, task: String) {
    ui.owner.run(|| {
        spawn(async move {
            let (reply, path) = oneshot::channel();
            ui.send(crate::node::Action::Files(Action::SavedPath {
                task,
                reply,
            }));
            let result = match path.await {
                Ok(Ok(path)) => element::open_path(shell_path(&path)).await,
                Ok(Err(error)) => Err(error.to_string()),
                Err(_) => Err("无法读取本机任务。".into()),
            };
            if let Err(error) = result {
                ui.message.set(format!("无法打开文件：{error}"));
            }
        });
    });
}

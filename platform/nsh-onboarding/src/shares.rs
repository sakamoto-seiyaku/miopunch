use std::path::PathBuf;

use miopunch_native_probe::{
    file_transfer::{FileError, FileState, FileTaskStatus},
    native_client::{
        ClientError, FileReceiveFolder, FileSelection, FileShareItem, FileShareItemOutcome,
        FileShareStatus, NativeClient, OwnedFileSelection,
    },
};
use nsh_core::{
    element::{self, dynamic, each, when},
    file_dialog::OpenDialog,
    prelude::*,
};
use tokio::sync::oneshot;

use crate::{
    Ui, control,
    diagnostics::{
        self, DiagnosticError, ServiceDiagnostic, ServiceSlot, sanitize_diagnostic_text,
    },
    file_picker, peer_label, shell_path,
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
    latest_error: Option<DiagnosticError>,
}

impl Snapshot {
    fn current_error_text(&self) -> Option<String> {
        for task in &self.tasks {
            if let Some(error) = task_error(task) {
                return Some(error);
            }
        }
        for share in &self.shares {
            for item in &share.items {
                match &item.outcome {
                    FileShareItemOutcome::Task { status } => {
                        if let Some(error) = task_error(status) {
                            return Some(error);
                        }
                    }
                    FileShareItemOutcome::InvalidSource { detail } => {
                        return Some(format!(
                            "源文件不可读 · {}",
                            sanitize_diagnostic_text(detail)
                        ));
                    }
                    FileShareItemOutcome::FailedToStart { reason } => {
                        return Some(sanitize_diagnostic_text(&reason.to_string()));
                    }
                    FileShareItemOutcome::Queued { .. }
                    | FileShareItemOutcome::NotStarted { .. } => {}
                }
            }
        }
        if let Some(Err(error)) = &self.receive_folder {
            return Some(sanitize_diagnostic_text(error));
        }
        None
    }

    pub(crate) fn sync_error_from(&mut self, previous: &Self) {
        self.latest_error =
            diagnostics::sync_error(previous.latest_error.as_ref(), self.current_error_text());
    }

    pub(crate) fn diagnostic(&self) -> ServiceDiagnostic {
        let mut active = 0usize;
        let mut total = self.tasks.len();

        for task in &self.tasks {
            if task.state.active() {
                active += 1;
            }
        }
        for share in &self.shares {
            total += share.items.len();
            for item in &share.items {
                match &item.outcome {
                    FileShareItemOutcome::Queued { .. } => active += 1,
                    FileShareItemOutcome::Task { status } if status.state.active() => active += 1,
                    _ => {}
                }
            }
        }
        let toggle = if self.receiving { "开" } else { "关" };
        ServiceDiagnostic {
            slot: ServiceSlot {
                name: "文件",
                status: format!("{toggle}(活动 {active}/总 {total})"),
            },
            error: self.latest_error.clone(),
        }
    }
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
                    .map_err(|error| sanitize_diagnostic_text(&error.to_string())),
            ),
            shares,
            tasks,
            latest_error: None,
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

pub(crate) fn panel(ui: Ui) -> AnyElement {
    let send = move |action| ui.send(crate::node::Action::Files(action));
    let folder = computed(move || ui.state.with(|state| state.files.receive_folder.clone()));
    let receiving = computed(move || ui.state.with(|state| state.files.receiving));
    let selections = computed(move || {
        ui.state
            .with(|state| state.files.selection.iter().cloned().collect::<Vec<_>>())
    });
    let groups = computed(move || {
        ui.state
            .with(|state| state.files.shares.iter().rev().cloned().collect::<Vec<_>>())
    });
    let tasks = computed(move || {
        ui.state
            .with(|state| state.files.tasks.iter().rev().cloned().collect::<Vec<_>>())
    });
    view()
        .gap_3()
        .child(dynamic(move || {
            folder.with(|folder| {
                folder
                    .clone()
                    .map(|folder| receive_destination(folder, send))
                    .unwrap_or_default()
            })
        }))
        .child(file_picker::button(
            "选择接收文件夹…",
            OpenDialog::folders().title("选择接收文件夹"),
            ui.owner,
            move |paths| match <[PathBuf; 1]>::try_from(paths) {
                Ok([path]) => send(Action::SetReceiveFolder(
                    FileReceiveFolder::ChosenDirectory(path),
                )),
                Err(_) => ui.message.set("请选择一个接收文件夹。".into()),
            },
            move |error| ui.message.set(format!("无法打开文件夹选择窗口：{error}")),
        ))
        .child(
            when(receiving, move || {
                control("关闭文件接收", move || send(Action::Receive(false)))
            })
            .otherwise(move || control("开启文件接收", move || send(Action::Receive(true)))),
        )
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
        )
        .child(each(
            selections,
            |selection| selection.id,
            move |selection, _| selection_controls(ui, selection, send),
        ))
        .child(each(
            groups,
            |group| group.id,
            move |group, _| share_group(ui, group, send),
        ))
        .child(each(
            tasks,
            |task| task.id.clone(),
            move |task, _| task_row(ui, task, send),
        ))
        .into_element()
}

fn receive_destination(
    folder: Result<(FileReceiveFolder, PathBuf), String>,
    send: impl Fn(Action) + Copy + 'static,
) -> Vec<AnyElement> {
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
    let mut elements = vec![text(location).into_element()];
    if chosen {
        elements.push(control("使用系统下载目录", move || {
            send(Action::SetReceiveFolder(FileReceiveFolder::SystemDownloads))
        }));
    }
    elements
}

fn selection_controls(
    ui: Ui,
    selection: ReadSignal<SelectionRef>,
    send: impl Fn(Action) + Copy + 'static,
) -> Vec<AnyElement> {
    let id = selection.get_untracked().id;
    let targets = computed(move || ui.state.with(|state| state.files.targets.clone()));
    vec![
        dynamic(move || {
            selection.with(|selection| {
                selection
                    .names
                    .iter()
                    .cloned()
                    .map(text)
                    .collect::<Vec<_>>()
            })
        }),
        control("取消选择", move || send(Action::Clear(id))),
        when(
            move || targets.with(Vec::is_empty),
            || text("没有可接收文件的设备。"),
        )
        .into_element(),
        each(targets, String::clone, move |target, _| {
            // The row is owned by the exact selection and destination.
            let peer = target.get_untracked();
            let label = peer.clone();
            control(
                move || {
                    ui.state
                        .with(|state| format!("发送给 {}", peer_label(&state.devices, &label)))
                },
                move || {
                    send(Action::Submit {
                        selection: id,
                        peer: peer.clone(),
                    })
                },
            )
        }),
    ]
}

fn task_row(
    ui: Ui,
    task: ReadSignal<FileTaskStatus>,
    send: impl Fn(Action) + Copy + 'static,
) -> AnyElement {
    let id = task.get_untracked().id;
    let status_note = computed(move || task.with(task_error));
    let resumed = computed(move || task.with(|task| resumed_text(task.resumed_bytes)));
    let saved_path =
        computed(move || task.with(|task| task.saved_receive_path().map(PathBuf::from)));
    let actions = computed(move || {
        task.with(|task| {
            let mut actions = Vec::new();
            if task.saved_receive_path().is_some() {
                actions.push(TaskAction::Open(task.directory));
            } else if task.state == FileState::AwaitingApproval && task.direction == "receive" {
                actions.extend([TaskAction::Approve, TaskAction::Reject]);
            } else if task.state.active() && task.state != FileState::Cancelling {
                actions.push(TaskAction::Cancel);
            }
            actions
        })
    });
    let retained = computed(move || task.with(retained_actions));
    view()
        .p_3()
        .gap_2()
        .rounded(px(8.0))
        .bg(move || nsh_base::theme().muted)
        .child(text(move || {
            task.with(|task| {
                let name = task
                    .receipt
                    .as_ref()
                    .map_or(&task.name, |receipt| &receipt.saved_name);
                let peer = ui
                    .state
                    .with(|state| peer_label(&state.devices, &task.peer));
                let direction = if task.direction == "receive" {
                    "来自设备"
                } else {
                    "发给设备"
                };
                format!("{name} · {direction} {peer}")
            })
        }))
        .child(text(move || task.with(task_progress)))
        .child(dynamic(move || status_note.get().map(text)))
        .child(dynamic(move || resumed.get().map(text)))
        .child(dynamic(move || {
            saved_path.with(|path| {
                path.as_ref()
                    .map(|path| text(shell_path(path).display().to_string()))
            })
        }))
        .child(task_controls(ui, id.clone(), actions, send))
        .child(view().gap_1().child(task_controls(ui, id, retained, send)))
        .into_element()
}

fn share_group(
    ui: Ui,
    group: ReadSignal<FileShareStatus>,
    send: impl Fn(Action) + Copy + 'static,
) -> AnyElement {
    let id = group.get_untracked().id;
    let items = computed(move || group.with(|group| group.items.clone()));
    let can_cancel = computed(move || {
        group.with(|group| {
            group.items.iter().any(|item| match &item.outcome {
                FileShareItemOutcome::Queued { .. } => true,
                FileShareItemOutcome::Task { status } => {
                    status.state.active() && status.state != FileState::Cancelling
                }
                _ => false,
            })
        })
    });
    view()
        .p_3()
        .gap_2()
        .rounded(px(8.0))
        .bg(move || nsh_base::theme().muted)
        .child(text(move || group.with(|group| {
            let peer = ui.state.with(|state| peer_label(&state.devices, &group.peer));
            let saved = group.items.iter().filter(|item| {
                matches!(&item.outcome, FileShareItemOutcome::Task { status } if status.receipt.is_some())
            }).count();
            let unit = if group.items.iter().any(|item| item.directory) { "项" } else { "个文件" };
            format!("发给设备 {peer} · 已保存 {saved} / {} {unit}", group.items.len())
        })))
        .child(view().gap_2().child(each(items, |item| item.entry_id, move |item, _| {
            share_item(ui, item, send)
        })))
        .child(when(can_cancel, move || control("取消这次发送", move || send(Action::CancelShare(id)))))
        .into_element()
}

fn share_item(
    ui: Ui,
    item: ReadSignal<FileShareItem>,
    send: impl Fn(Action) + Copy + 'static,
) -> AnyElement {
    let id = item.get_untracked().task_id;
    let outcome = computed(move || item.with(|item| share_item_outcome(&item.outcome)));
    let resumed = computed(move || {
        item.with(|item| match &item.outcome {
            FileShareItemOutcome::Task { status } => resumed_text(status.resumed_bytes),
            _ => None,
        })
    });
    let actions = computed(move || {
        item.with(|item| match &item.outcome {
            FileShareItemOutcome::Task { status } => retained_actions(status),
            _ => Vec::new(),
        })
    });
    view()
        .gap_1()
        .child(text(move || {
            item.with(|item| {
                if let FileShareItemOutcome::Task { status } = &item.outcome
                    && let Some(receipt) = &status.receipt
                    && receipt.saved_name != item.name
                {
                    return format!("{} → {}", item.name, receipt.saved_name);
                }
                item.name.clone()
            })
        }))
        .child(text(move || outcome.with(|(label, _)| label.clone())))
        .child(dynamic(move || resumed.get().map(text)))
        .child(dynamic(move || {
            outcome.with(|(_, error)| error.clone().map(text))
        }))
        .child(view().gap_1().child(task_controls(ui, id, actions, send)))
        .into_element()
}

fn share_item_outcome(outcome: &FileShareItemOutcome) -> (String, Option<String>) {
    match outcome {
        FileShareItemOutcome::Queued { waiting_for_slot } => {
            let label = if *waiting_for_slot {
                "等待传输位置"
            } else {
                "等待发送"
            };
            (label.into(), None)
        }
        FileShareItemOutcome::InvalidSource { detail } => (
            format!("无法读取 · {}", sanitize_diagnostic_text(detail)),
            None,
        ),
        FileShareItemOutcome::NotStarted { .. } => ("已取消 · 未开始".into(), None),
        FileShareItemOutcome::FailedToStart { reason } => (
            "发送失败 · 未开始".into(),
            Some(sanitize_diagnostic_text(&reason.to_string())),
        ),
        FileShareItemOutcome::Task { status } => (task_progress(status), task_error(status)),
    }
}

fn task_progress(task: &FileTaskStatus) -> String {
    format!(
        "{} · {} / {} 字节",
        task_state(task.state),
        task.bytes,
        task.size
    )
}

fn resumed_text(bytes: u64) -> Option<String> {
    (bytes > 0).then(|| format!("续传 · 已保留 {bytes} 字节"))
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
        error => Some(sanitize_diagnostic_text(&error.to_string())),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum TaskAction {
    Open(bool),
    Approve,
    Reject,
    Cancel,
    ClearPartial,
    CheckSaved,
    Continue,
    Reselect(bool),
    CheckOriginal,
    Abandon,
    Remove,
}

fn retained_actions(task: &FileTaskStatus) -> Vec<TaskAction> {
    if task.direction == "receive" && task.state == FileState::Paused {
        return vec![TaskAction::ClearPartial];
    }
    let mut actions = Vec::new();
    if task.direction == "send" {
        if task.can_check_saved
            && matches!(task.state, FileState::Paused | FileState::ResultUnconfirmed)
        {
            actions.push(TaskAction::CheckSaved);
        } else if task.state == FileState::Paused && task.error != Some(FileError::RestartRequired)
        {
            if matches!(
                task.error,
                Some(FileError::SourceFailed | FileError::IntegrityMismatch)
            ) {
                actions.extend([
                    TaskAction::Reselect(task.directory),
                    TaskAction::CheckOriginal,
                ]);
            } else {
                actions.push(TaskAction::Continue);
            }
        }
        match task.state {
            FileState::Paused | FileState::ResultUnconfirmed => actions.push(TaskAction::Abandon),
            FileState::Complete => actions.push(TaskAction::Remove),
            _ => (),
        }
    }
    actions
}

fn task_controls(
    ui: Ui,
    id: String,
    actions: Memo<Vec<TaskAction>>,
    send: impl Fn(Action) + Copy + 'static,
) -> AnyElement {
    // A task keeps the same control while its action remains available.
    each(
        actions,
        |action| *action,
        move |action, _| {
            let id = id.clone();
            let action = action.get_untracked();
            match action {
                TaskAction::Open(directory) => control(
                    if directory {
                        "打开文件夹"
                    } else {
                        "打开文件"
                    },
                    move || open_saved_file(ui, id.clone()),
                ),
                TaskAction::Approve | TaskAction::Reject => {
                    let approve = action == TaskAction::Approve;
                    control(
                        if approve {
                            "接收文件"
                        } else {
                            "拒绝文件"
                        },
                        move || {
                            send(Action::Decide {
                                task: id.clone(),
                                approve,
                            })
                        },
                    )
                }
                TaskAction::Cancel => {
                    control("取消传输", move || send(Action::Cancel(id.clone())))
                }
                TaskAction::ClearPartial => control("清理半文件", move || {
                    send(Action::ClearPartial(id.clone()))
                }),
                TaskAction::CheckSaved => control("核查保存结果", move || {
                    send(Action::CheckResult(id.clone()))
                }),
                TaskAction::Continue => control("继续", move || {
                    send(Action::Continue {
                        task: id.clone(),
                        source: None,
                    })
                }),
                TaskAction::Reselect(directory) => file_picker::button(
                    "重新选择源文件…",
                    if directory {
                        OpenDialog::folders()
                    } else {
                        OpenDialog::files()
                    },
                    ui.owner,
                    move |paths| {
                        if let Ok([path]) = <[PathBuf; 1]>::try_from(paths) {
                            send(Action::Continue {
                                task: id.clone(),
                                source: Some(path),
                            });
                        }
                    },
                    move |error| ui.message.set(format!("无法打开文件选择窗口：{error}")),
                ),
                TaskAction::CheckOriginal => control("核对原任务", move || {
                    send(Action::CheckResult(id.clone()))
                }),
                TaskAction::Abandon => control("放弃", move || send(Action::Abandon(id.clone()))),
                TaskAction::Remove => {
                    control("移除记录", move || send(Action::Abandon(id.clone())))
                }
            }
        },
    )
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

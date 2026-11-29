use std::{collections::HashSet, path::PathBuf};

use miopunch_native_probe::{
    file_transfer::{FileState, FileTaskStatus},
    native_client::{
        ClientError, FileSelection, FileShareItemOutcome, FileShareStatus, NativeClient,
        OwnedFileSelection,
    },
};
use nsh_core::{element, file_dialog::OpenDialog, prelude::*};

use crate::{Ui, control, file_picker, short_id};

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
    tasks: Vec<FileTaskStatus>,
}

pub(crate) enum Action {
    Select(Vec<PathBuf>),
    Clear(u64),
    Submit { selection: u64, peer: String },
    CancelShare(u64),
    Receive(bool),
    Cancel(String),
    Decide { task: String, approve: bool },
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
                let files = OwnedFileSelection::open(paths).await?;
                self.next_selection += 1;
                self.selection = Some((
                    SelectionRef {
                        id: self.next_selection,
                        names: files.names().map(str::to_owned).collect(),
                    },
                    files,
                ));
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
            Action::Receive(true) => client.enable_downloads_files().await?,
            Action::Receive(false) => client.disable_files().await?,
            Action::Cancel(task) => {
                client.cancel_file(&task)?;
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
        let tasks = client.file_tasks();
        Snapshot {
            selection: self
                .selection
                .as_ref()
                .map(|(selection, _)| selection.clone()),
            targets,
            receiving: client.files_enabled(),
            shares: client.file_shares(),
            tasks,
        }
    }
}

pub(crate) fn panel(ui: Ui, snapshot: Snapshot) -> AnyElement {
    let send = move |action| ui.send(crate::node::Action::Files(action));
    let receiving = snapshot.receiving;
    let mut section = view()
        .gap_3()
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
                .on_file_drop(move |event: &element::FileDropEvent| {
                    if event.uris.is_empty() {
                        return;
                    }
                    match event
                        .uris
                        .iter()
                        .map(|uri| FileSelection::path_from_drop(uri))
                        .collect()
                    {
                        Some(paths) => send(Action::Select(paths)),
                        None => ui.message.set("无法读取拖入的文件。".into()),
                    }
                })
                .child(text("将文件拖到这里"))
                .child(file_picker::button(
                    "选择文件…",
                    OpenDialog::files().multiple(true),
                    ui.owner,
                    move |paths| send(Action::Select(paths)),
                    move |_| ui.message.set("无法打开文件选择窗口。".into()),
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
                format!("发送给设备 {}", short_id(&peer)),
                move || {
                    send(Action::Submit {
                        selection: id,
                        peer: peer.clone(),
                    });
                },
            ));
        }
    }
    let mut shared_tasks = HashSet::new();
    for group in snapshot.shares.iter().rev() {
        shared_tasks.extend(group.items.iter().filter_map(|item| match &item.outcome {
            FileShareItemOutcome::Task { status } => Some(status.id.as_str()),
            _ => None,
        }));
        section = section.child(share_group(group, send));
    }
    let standalone_tasks = snapshot
        .tasks
        .into_iter()
        .filter(|task| task.direction != "send" || !shared_tasks.contains(task.id.as_str()));
    for task in standalone_tasks.rev() {
        let state = task_state(task.state);
        let peer = short_id(&task.peer);
        let direction = if task.direction == "send" {
            format!("发给设备 {peer}")
        } else {
            format!("来自设备 {peer}")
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
            .child(text(format!("{name} · {direction}")))
            .child(text(format!(
                "{state} · {} / {} 字节",
                task.bytes, task.size
            )));
        if let Some(error) = task.error {
            row = row.child(text(error.to_string()));
        }
        if task.state == FileState::AwaitingApproval && task.direction == "receive" {
            let approval = task.id.clone();
            let rejection = task.id;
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
        } else if !task.state.terminal() && task.state != FileState::Cancelling {
            let id = task.id;
            row = row.child(control("取消传输", move || {
                send(Action::Cancel(id.clone()))
            }));
        }
        section = section.child(row);
    }
    section.into_element()
}

fn share_group(group: &FileShareStatus, send: impl Fn(Action) + Copy + 'static) -> AnyElement {
    let id = group.id;
    let peer = short_id(&group.peer);
    let (mut saved, mut can_cancel) = (0, false);
    let mut items = view().gap_2();
    for item in &group.items {
        let mut name = item.name.clone();
        let (state, error) = match &item.outcome {
            FileShareItemOutcome::Queued => {
                can_cancel = true;
                ("等待发送".into(), None)
            }
            FileShareItemOutcome::NotStarted { .. } => ("已取消 · 未开始".into(), None),
            FileShareItemOutcome::FailedToStart { reason } => {
                ("发送失败 · 未开始".into(), Some(*reason))
            }
            FileShareItemOutcome::Task { status } => {
                if let Some(receipt) = &status.receipt {
                    saved += 1;
                    if receipt.saved_name != name {
                        name = format!("{name} → {}", receipt.saved_name);
                    }
                }
                can_cancel |= !status.state.terminal() && status.state != FileState::Cancelling;
                (
                    format!(
                        "{} · {} / {} 字节",
                        task_state(status.state),
                        status.bytes,
                        status.size
                    ),
                    status.error,
                )
            }
        };
        let mut row = view().gap_1().child(text(name)).child(text(state));
        if let Some(error) = error {
            row = row.child(text(error.to_string()));
        }
        items = items.child(row);
    }
    let mut section = view()
        .p_3()
        .gap_2()
        .rounded(px(8.0))
        .bg(move || nsh_base::theme().muted)
        .child(text(format!(
            "发给设备 {peer} · 已保存 {saved} / {} 个文件",
            group.items.len()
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
        FileState::Saving => "正在保存",
        FileState::Cancelling => "正在取消",
        FileState::Complete => "已保存",
        FileState::Failed => "失败",
        FileState::Cancelled => "已取消",
    }
}

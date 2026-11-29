use std::path::PathBuf;

use miopunch_native_probe::{
    file_transfer::{FileState, FileTaskStatus},
    native_client::{ClientError, FileSelection, NativeClient},
};
use nsh_core::{element, prelude::*};

use crate::{Ui, control, short_id};

#[derive(Clone, PartialEq)]
pub(crate) struct SelectionRef {
    id: u64,
    name: String,
}

#[derive(Clone, Default, PartialEq)]
pub(crate) struct Snapshot {
    selection: Option<SelectionRef>,
    targets: Vec<String>,
    receiving: bool,
    tasks: Vec<FileTaskStatus>,
}

pub(crate) enum Action {
    Select(PathBuf),
    Clear(u64),
    Submit { selection: u64, peer: String },
    Receive(bool),
    Cancel(String),
    Decide { task: String, approve: bool },
}

#[derive(Default)]
pub(crate) struct Controller {
    selection: Option<(SelectionRef, FileSelection)>,
    next_selection: u64,
}

impl Controller {
    pub(crate) async fn perform(
        &mut self,
        client: &NativeClient,
        action: Action,
    ) -> Result<(), ClientError> {
        match action {
            Action::Select(path) => {
                let file = FileSelection::open(path).await?;
                self.next_selection += 1;
                self.selection = Some((
                    SelectionRef {
                        id: self.next_selection,
                        name: file.name().to_owned(),
                    },
                    file,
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
    ) -> Result<String, ClientError> {
        let peer = peer.parse()?;
        // Re-check the device is an eligible member and the selection still
        // refers to the same opened object before taking ownership of it.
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
        let (_, file) = self.selection.take().expect("current share selection");
        client.send_selected_file(peer, file).await
    }

    pub(crate) async fn snapshot(&self, client: &NativeClient) -> Snapshot {
        Snapshot {
            selection: self
                .selection
                .as_ref()
                .map(|(selection, _)| selection.clone()),
            targets: client
                .file_targets()
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|peer| peer.to_string())
                .collect(),
            receiving: client.files_enabled(),
            tasks: client.file_tasks(),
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
                    let [uri] = event.uris.as_slice() else {
                        ui.message.set("请拖入一个文件。".into());
                        return;
                    };
                    match FileSelection::path_from_drop(uri) {
                        Some(path) => send(Action::Select(path)),
                        None => ui.message.set("无法读取拖入的文件。".into()),
                    }
                })
                .child(text("将一个文件拖到这里"))
                .child(control("选择文件…", move || {
                    spawn(async move {
                        match element::pick_paths(nsh_core::file_dialog::OpenDialog::files()).await
                        {
                            Ok(Some(paths)) if paths.len() == 1 => {
                                send(Action::Select(
                                    paths.into_iter().next().expect("selected file"),
                                ));
                            }
                            Ok(_) => (),
                            Err(_) => ui.message.set("无法打开文件选择窗口。".into()),
                        }
                    });
                })),
        );
    if let Some(selection) = snapshot.selection {
        let id = selection.id;
        section = section
            .child(text(selection.name))
            .child(control("取消选择", move || send(Action::Clear(id))));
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
    for task in snapshot.tasks.into_iter().rev() {
        let state = match task.state {
            FileState::AwaitingApproval => "等待批准",
            FileState::Preparing => "准备中",
            FileState::Transferring => "传输中",
            FileState::Interrupted => "正在续传",
            FileState::Saving => "正在保存",
            FileState::Cancelling => "正在取消",
            FileState::Complete => "已保存",
            FileState::Failed => "失败",
            FileState::Cancelled => "已取消",
        };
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

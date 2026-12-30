#[cfg(not(target_os = "android"))]
use std::path::Path;
#[cfg(any(test, feature = "host-runtime"))]
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

#[cfg(all(any(not(target_os = "android"), test), feature = "host-runtime"))]
use miocube_native::native_client::{ClientError, FileShareItem};
#[cfg(feature = "host-runtime")]
use miocube_native::{
    file_transfer::{FileError, FileState, FileTaskStatus},
    native_client::{FileReceiveFolder, FileShareItemOutcome, FileShareStatus},
};
#[cfg(all(not(feature = "host-runtime"), any(not(target_os = "android"), test)))]
use miocube_types::host_ipc::FileShareItemDto as FileShareItem;
#[cfg(not(feature = "host-runtime"))]
use miocube_types::{
    files::FileError,
    host_ipc::{
        FileReceiveFolderDto as FileReceiveFolder, FileShareItemOutcomeDto as FileShareItemOutcome,
        FileShareStatusDto as FileShareStatus, FileStateDto as FileState,
        FileTaskStatusDto as FileTaskStatus,
    },
};
#[cfg(all(not(target_os = "android"), not(feature = "host-runtime")))]
type ClientError = Box<dyn std::error::Error + Send + Sync>;
use nsh_core::{
    Color,
    element::{dynamic, each, when},
    prelude::*,
};
#[cfg(not(target_os = "android"))]
use nsh_core::element;
#[cfg(any(not(target_os = "android"), feature = "host-runtime", test))]
use tokio::sync::oneshot;

#[cfg(any(test, feature = "host-runtime"))]
use crate::diagnostics;
use crate::{
    Ui,
    diagnostics::{DiagnosticError, ServiceDiagnostic, ServiceSlot, sanitize_diagnostic_text},
    peer_label,
};

use crate::{
    devices_v3::InboundFileOffer,
    ui_kit::{self, ButtonVariant, ProgressTone, UiPalette},
};

#[cfg(any(not(target_os = "android"), test))]
use crate::launch::file_action_error;
#[cfg(not(target_os = "android"))]
use crate::ui_icons::{UiIcon, icon_view};
#[cfg(not(target_os = "android"))]
use crate::{file_picker, shell_path};

#[cfg(not(target_os = "android"))]
thread_local! {
    static ACTIVE_PALETTE: std::cell::Cell<Option<UiPalette>> = const { std::cell::Cell::new(None) };
}

fn action_row() -> View {
    view().flex_row().flex_wrap().items_center().gap(px(6.0))
}

#[cfg(not(target_os = "android"))]
pub(super) fn file_control(label: &'static str, action: impl Fn() + 'static) -> AnyElement {
    let p = ACTIVE_PALETTE
        .with(|slot| slot.get())
        .unwrap_or_else(|| ui_kit::palette(false));
    ui_kit::action_button_sm(label, ButtonVariant::Secondary, p, action).into_element()
}

fn task_button(label: &'static str, p: UiPalette, action: impl Fn() + 'static) -> AnyElement {
    ui_kit::action_button_xs(label, ButtonVariant::Secondary, p, action).into_element()
}

fn progress_tone(state: FileState) -> ProgressTone {
    match state {
        FileState::Complete => ProgressTone::Done,
        FileState::Paused => ProgressTone::Paused,
        FileState::Failed
        | FileState::Cancelled
        | FileState::NotSent
        | FileState::ResultUnconfirmed => ProgressTone::Interrupted,
        _ => ProgressTone::Running,
    }
}

fn state_color(state: FileState, p: UiPalette) -> Color {
    progress_tone(state).fill(p)
}

fn state_background(state: FileState, p: UiPalette) -> Color {
    match progress_tone(state) {
        ProgressTone::Done => p.green_soft,
        ProgressTone::Paused => p.amber_soft,
        ProgressTone::Interrupted => p.red_soft,
        ProgressTone::Running => p.accent_soft,
    }
}

fn task_bar(task: &FileTaskStatus, p: UiPalette) -> AnyElement {
    let ratio = if task.size == 0 {
        if task.state == FileState::Complete {
            1.0
        } else {
            0.0
        }
    } else {
        task.bytes as f32 / task.size as f32
    };
    ui_kit::progress_bar(ratio, progress_tone(task.state), p).into_element()
}

#[cfg(any(test, feature = "host-runtime"))]
const RATE_WINDOW: Duration = Duration::from_secs(6);
#[cfg(any(test, feature = "host-runtime"))]
const MIN_RATE_SPAN: Duration = Duration::from_millis(100);

#[derive(Clone, PartialEq)]
pub(crate) struct SelectionRef {
    pub(crate) id: u64,
    pub(crate) names: Vec<String>,
}

#[cfg(any(test, feature = "host-runtime"))]
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum ErrorKey {
    ReceiveFolder,
    Task(String),
    ShareItem(u64, usize),
}

#[derive(Clone, Default, PartialEq)]
pub(crate) struct Snapshot {
    selection: Option<SelectionRef>,
    targets: Vec<String>,
    receiving: bool,
    pub(crate) allowed_peers: Vec<String>,
    shares: Vec<FileShareStatus>,
    receive_folder: Option<Result<(FileReceiveFolder, PathBuf), String>>,
    tasks: Vec<FileTaskStatus>,
    task_rates: BTreeMap<String, u64>,
    #[cfg(any(test, feature = "host-runtime"))]
    active_errors: BTreeMap<ErrorKey, DiagnosticError>,
    latest_error: Option<DiagnosticError>,
}

fn all_tasks<'a>(
    tasks: &'a [FileTaskStatus],
    shares: &'a [FileShareStatus],
) -> impl Iterator<Item = &'a FileTaskStatus> {
    tasks.iter().chain(shares.iter().flat_map(|share| {
        share.items.iter().filter_map(|item| match &item.outcome {
            FileShareItemOutcome::Task { status } => Some(status.as_ref()),
            _ => None,
        })
    }))
}

impl Snapshot {
    #[cfg(windows)]
    pub(crate) fn selection_id(&self) -> Option<u64> {
        self.selection.as_ref().map(|selection| selection.id)
    }

    pub(crate) fn receiving_enabled(&self) -> bool {
        self.receiving
    }

    #[cfg(any(all(not(target_os = "android"), not(target_arch = "wasm32")), test))]
    pub(crate) fn receive_folder_info(&self) -> Option<(bool, PathBuf)> {
        self.receive_folder
            .as_ref()
            .and_then(|res| res.as_ref().ok())
            .map(|(kind, path)| {
                let is_custom = !matches!(kind, FileReceiveFolder::SystemDownloads);
                (is_custom, path.clone())
            })
    }

    #[cfg(any(all(not(target_os = "android"), not(target_arch = "wasm32")), test))]
    pub(crate) fn receive_folder_error(&self) -> Option<String> {
        self.receive_folder
            .as_ref()
            .and_then(|res| res.as_ref().err())
            .cloned()
    }

    pub(crate) fn active_transfer_count(&self) -> usize {
        all_tasks(&self.tasks, &self.shares)
            .filter(|task| progress_tone(task.state) == ProgressTone::Running)
            .count()
    }

    pub(crate) fn inbound_offer(&self) -> Option<InboundFileOffer> {
        let task = self.tasks.iter().rev().find(|task| {
            task.direction == "receive" && task.state == FileState::AwaitingApproval
        })?;
        let save_destination = self
            .receive_folder
            .as_ref()
            .and_then(|folder| folder.as_ref().ok())
            .map(|(_, path)| path.display().to_string());
        Some(InboundFileOffer {
            task_id: task.id.clone(),
            peer_id: task.peer.clone(),
            name: task.name.clone(),
            size_bytes: task.size,
            save_destination,
        })
    }

    pub(crate) fn active_rate(&self) -> u64 {
        let mut seen = BTreeSet::new();
        let mut total = 0u64;
        for task in all_tasks(&self.tasks, &self.shares) {
            if task.state.active() && seen.insert(task.id.as_str()) {
                total = total.saturating_add(self.task_rates.get(&task.id).copied().unwrap_or(0));
            }
        }
        total
    }

    pub(crate) fn rate_for(&self, task_id: &str) -> Option<u64> {
        self.task_rates.get(task_id).copied()
    }

    fn counts(&self) -> (usize, usize) {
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
        (active, total)
    }

    #[cfg(not(target_os = "android"))]
    fn referenced_peers(&self) -> Vec<String> {
        let mut peers = Vec::new();
        let mut push_unique = |peer: &str| {
            if !peer.is_empty() && !peers.iter().any(|existing| existing == peer) {
                peers.push(peer.to_owned());
            }
        };
        for task in &self.tasks {
            if task.state.active() || task.state == FileState::Paused {
                push_unique(&task.peer);
            }
        }
        for share in &self.shares {
            push_unique(&share.peer);
        }
        for task in &self.tasks {
            push_unique(&task.peer);
        }
        for target in &self.targets {
            push_unique(target);
        }
        peers
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        receiving: bool,
        targets: Vec<String>,
        shares: Vec<FileShareStatus>,
        tasks: Vec<FileTaskStatus>,
        task_rates: BTreeMap<String, u64>,
    ) -> Self {
        let mut snapshot = Self {
            selection: None,
            targets,
            receiving,
            allowed_peers: Vec::new(),
            shares,
            receive_folder: Some(Ok((
                FileReceiveFolder::SystemDownloads,
                PathBuf::from("/tmp/downloads"),
            ))),
            tasks,
            task_rates,
            active_errors: BTreeMap::new(),
            latest_error: None,
        };
        snapshot.sync_error_from(&Self::default());
        snapshot
    }

    #[cfg(test)]
    pub(crate) fn set_test_receive_folder(&mut self, folder: FileReceiveFolder, path: PathBuf) {
        self.receive_folder = Some(Ok((folder, path)));
    }

    #[cfg(all(test, windows))]
    pub(crate) fn set_test_selection(&mut self, selection: SelectionRef) {
        self.selection = Some(selection);
    }

    #[cfg(any(test, feature = "host-runtime"))]
    fn collect_errors(&self) -> Vec<(ErrorKey, String)> {
        let mut errors = Vec::new();
        if let Some(Err(error)) = &self.receive_folder {
            errors.push((ErrorKey::ReceiveFolder, sanitize_diagnostic_text(error)));
        }
        for task in &self.tasks {
            if let Some(error) = task_error(task) {
                errors.push((ErrorKey::Task(task.id.clone()), error));
            }
        }
        for share in &self.shares {
            for item in &share.items {
                if let Some(error) = share_item_diagnostic_error(&item.outcome) {
                    errors.push((ErrorKey::ShareItem(share.id, item.entry_id), error));
                }
            }
        }
        errors
    }

    #[cfg(any(test, feature = "host-runtime"))]
    pub(crate) fn sync_error_from(&mut self, previous: &Self) {
        let mut active = BTreeMap::new();
        for (key, raw) in self.collect_errors() {
            if let Some(error) =
                diagnostics::sync_error(previous.active_errors.get(&key), Some(raw))
            {
                active.insert(key, error);
            }
        }
        self.latest_error = active.values().max_by_key(|error| error.seq).cloned();
        self.active_errors = active;
    }

    pub(crate) fn overview(&self, debug: bool) -> String {
        if debug {
            self.diagnostic().slot.status
        } else if self.receiving {
            "已开启文件接收".into()
        } else {
            "已关闭文件接收".into()
        }
    }

    pub(crate) fn diagnostic(&self) -> ServiceDiagnostic {
        let (active, total) = self.counts();
        let toggle = if self.receiving { "开" } else { "关" };
        let rate = self.active_rate();
        let status = if active > 0 && rate > 0 {
            format!("{toggle}(活动 {active}/总 {total} · {})", format_rate(rate))
        } else {
            format!("{toggle}(活动 {active}/总 {total})")
        };
        ServiceDiagnostic {
            slot: ServiceSlot {
                name: "文件",
                status,
            },
            error: self.latest_error.clone(),
        }
    }
}

#[derive(Default)]
#[cfg(any(test, feature = "host-runtime"))]
pub(crate) struct RateTracker {
    samples: BTreeMap<String, VecDeque<(Instant, u64)>>,
}

#[cfg(any(test, feature = "host-runtime"))]
impl RateTracker {
    fn update(&mut self, now: Instant, tasks: &[(&str, FileState, u64)]) -> BTreeMap<String, u64> {
        let mut active_ids = BTreeSet::new();
        let mut rates = BTreeMap::new();

        for &(id, state, bytes) in tasks {
            if !state.active() {
                continue;
            }
            active_ids.insert(id.to_owned());
            let history = self.samples.entry(id.to_owned()).or_default();
            if history.back().is_some_and(|(_, prev)| bytes < *prev) {
                history.clear();
            }
            match history.back_mut() {
                Some((prev_time, prev_bytes)) if *prev_time >= now => {
                    *prev_bytes = bytes;
                }
                _ => history.push_back((now, bytes)),
            }
            while history.len() > 2 && now.saturating_duration_since(history[1].0) >= RATE_WINDOW {
                history.pop_front();
            }
            if let (Some(&(first_time, first_bytes)), Some(&(last_time, last_bytes))) =
                (history.front(), history.back())
            {
                let span = last_time.saturating_duration_since(first_time);
                if span >= MIN_RATE_SPAN {
                    let delta = last_bytes.saturating_sub(first_bytes);
                    let rate = (delta as f64 / span.as_secs_f64()).round() as u64;
                    rates.insert(id.to_owned(), rate);
                }
            }
        }

        self.samples.retain(|id, _| active_ids.contains(id));
        rates
    }
}

pub(crate) fn format_rate(bytes_per_sec: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let value = bytes_per_sec as f64;
    if bytes_per_sec < 1024 {
        format!("{bytes_per_sec} B/s")
    } else if value < MIB {
        format!("{:.1} KB/s", value / KIB)
    } else if value < GIB {
        format!("{:.2} MB/s", value / MIB)
    } else {
        format!("{:.2} GB/s", value / GIB)
    }
}

#[cfg(any(not(target_os = "android"), test))]
fn parent_open_target(path: &Path) -> PathBuf {
    let normalized = shell_path(path);
    normalized
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or(normalized)
}

#[cfg_attr(not(feature = "host-runtime"), allow(dead_code))]
pub enum Action {
    #[cfg(any(not(target_os = "android"), test))]
    Select(Vec<PathBuf>),
    #[cfg(any(not(target_os = "android"), test))]
    Clear(u64),
    #[cfg(any(not(target_os = "android"), test))]
    Submit {
        selection: u64,
        peer: String,
    },
    #[cfg(not(target_os = "android"))]
    CancelShare(u64),
    #[cfg(any(not(target_os = "android"), test))]
    Receive(bool),
    #[cfg(any(not(target_os = "android"), test))]
    Access(String, bool),
    #[cfg(any(not(target_os = "android"), test))]
    SetReceiveFolder(FileReceiveFolder),
    #[cfg(any(not(target_os = "android"), test))]
    SavedPath {
        task: String,
        reply: oneshot::Sender<Result<PathBuf, ClientError>>,
    },
    Cancel(String),
    Abandon(String),
    ClearPartial(String),
    CheckResult(String),
    Continue {
        task: String,
        source: Option<PathBuf>,
    },
    Decide {
        task: String,
        approve: bool,
    },
}

#[cfg(all(feature = "host-runtime", any(windows, target_os = "android", test)))]
pub(crate) struct Inventory {
    pub(crate) targets: Vec<String>,
    pub(crate) receiving: bool,
    pub(crate) allowed_peers: Vec<String>,
    pub(crate) receive_folder: Option<Result<(FileReceiveFolder, PathBuf), String>>,
    pub(crate) shares: Vec<FileShareStatus>,
    pub(crate) tasks: Vec<FileTaskStatus>,
}

#[cfg(all(feature = "host-runtime", any(windows, target_os = "android", test)))]
impl RateTracker {
    pub(crate) fn snapshot(
        &mut self,
        selection: Option<SelectionRef>,
        mut inventory: Inventory,
    ) -> Snapshot {
        inventory.targets.sort_unstable();
        let grouped: BTreeSet<_> = inventory
            .shares
            .iter()
            .flat_map(|share| share.items.iter().map(|item| item.task_id.as_str()))
            .collect();
        inventory
            .tasks
            .retain(|task| task.direction == "receive" || !grouped.contains(task.id.as_str()));
        let samples: Vec<_> = all_tasks(&inventory.tasks, &inventory.shares)
            .map(|task| (task.id.as_str(), task.state, task.bytes))
            .collect();
        let task_rates = self.update(Instant::now(), &samples);
        Snapshot {
            selection,
            targets: inventory.targets,
            receiving: inventory.receiving,
            allowed_peers: inventory.allowed_peers,
            receive_folder: inventory.receive_folder.map(|result| {
                result.map_err(|error| {
                    #[cfg(not(target_os = "android"))]
                    return file_action_error(&error);
                    #[cfg(target_os = "android")]
                    sanitize_diagnostic_text(&error)
                })
            }),
            shares: inventory.shares,
            tasks: inventory.tasks,
            task_rates,
            active_errors: BTreeMap::new(),
            latest_error: None,
        }
    }
}

#[cfg(windows)]
pub(crate) fn accept_drop(ui: Ui, event: &element::FileDropEvent) {
    if event.uris.is_empty() {
        return;
    }
    match event
        .uris
        .iter()
        .map(|uri| url::Url::parse(uri).ok()?.to_file_path().ok())
        .collect()
    {
        Some(paths) => ui.send(crate::node::Action::Files(Action::Select(paths))),
        None => ui.message.set("无法读取拖入的文件。".into()),
    }
}

#[cfg(any(not(target_os = "android"), test))]
#[derive(Clone, PartialEq)]
struct ReceiveAccess {
    peer: String,
    name: String,
    allowed: bool,
}

#[cfg(any(not(target_os = "android"), test))]
impl ReceiveAccess {
    fn label(&self) -> String {
        let verb = if self.allowed { "禁止" } else { "允许" };
        format!("{verb} {} 发送文件", self.name)
    }

    fn toggle(&self) -> Action {
        Action::Access(self.peer.clone(), !self.allowed)
    }
}

pub(crate) fn panel(ui: Ui) -> AnyElement {
    #[cfg(not(target_os = "android"))]
    return files_view(ui, None);
    #[cfg(target_os = "android")]
    android_files_view(ui, None)
}

/// Files workbench scoped to one full node ID, for the device-detail Files tab.
pub fn peer_files_view(ui: Ui, peer_node_id: impl Into<String>) -> AnyElement {
    #[cfg(not(target_os = "android"))]
    return files_view(ui, Some(peer_node_id.into()));
    #[cfg(target_os = "android")]
    android_files_view(ui, Some(peer_node_id.into()))
}

#[cfg(any(target_os = "android", test))]
pub(super) fn android_download_text(
    task: &FileTaskStatus,
    state: &crate::node::Snapshot,
) -> Option<String> {
    if task.direction != "receive" {
        return None;
    }
    let export = download_export_text(state.downloads_export.get(&task.id)?);
    Some(match task.saved_receive_path() {
        Some(path) => format!("{export}\n应用私有收件 · {}", path.display()),
        None => export,
    })
}

#[cfg(any(target_os = "android", test))]
fn download_export_text(state: &crate::node::DownloadExportState) -> String {
    use crate::node::{DownloadExportStage as Stage, DownloadExportState as State};
    match state {
        State::PrivateReceived { retry: None } => "已私有接收 · 等待导出到系统下载".into(),
        State::Reserved { retry: None, .. } => "已预留导出位置".into(),
        State::PrivateReceived { retry: Some(retry) } => {
            format!("等待重试导出 · {}", sanitize_diagnostic_text(&retry.reason))
        }
        State::Reserved {
            retry: Some(retry), ..
        } => {
            format!(
                "已预留导出位置 · 等待重试复制 · {}",
                sanitize_diagnostic_text(&retry.reason)
            )
        }
        State::Copied {
            bytes,
            confirmation,
            ..
        } => {
            let copied = format!("已复制 {bytes} 字节");
            match confirmation {
                None => format!("{copied} · 等待发布"),
                Some(retry) => format!(
                    "{copied} · 等待确认下载发布结果，将自动重试 · {}",
                    sanitize_diagnostic_text(&retry.reason)
                ),
            }
        }
        State::Published {
            uri,
            display_name,
            relative_path,
        } => format!("已发布到下载目录 · {display_name}\n{relative_path}\n{uri}"),
        State::PublicationUnknown { last_confirmed_uri } => {
            let status = "下载发布状态未知 · 为避免重复，不会自动重新导出。请在系统下载中查看。";
            match last_confirmed_uri {
                Some(uri) => format!("{status}\n上次确认的下载位置 · {uri}"),
                None => status.into(),
            }
        }
        State::Failed {
            stage,
            error,
            cleanup_attempted,
            ..
        } => {
            let stage = match stage {
                Stage::ReadSource => "读取源文件",
                Stage::Reserve => "预留下载位置",
                Stage::Copy => "复制",
                Stage::Publish => "发布",
                Stage::Checkpoint => "记录导出状态",
            };
            let cleanup = if *cleanup_attempted {
                "已尝试清理"
            } else {
                "未尝试清理"
            };
            format!(
                "导出失败 · {stage} · {} · {cleanup}",
                sanitize_diagnostic_text(error)
            )
        }
    }
}

#[cfg(all(feature = "host-runtime", any(target_os = "android", test)))]
pub(crate) enum FilePick {
    Send(miocube_native::native_client::EndpointId),
    Reselect(String),
}

#[cfg(all(feature = "host-runtime", any(target_os = "android", test)))]
impl FilePick {
    // The intent belongs to this request, not the current screen or the last button pressed.
    pub(crate) async fn receive<T>(
        self,
        result: oneshot::Receiver<Result<T, String>>,
    ) -> Result<(Self, T), String> {
        let picked = result.await.map_err(|_| "文件选择已取消。")??;
        Ok((self, picked))
    }
}

#[cfg(target_os = "android")]
fn android_files_view(ui: Ui, peer: Option<String>) -> AnyElement {
    let p = ui.palette();
    let pick = peer.clone();
    let tasks = computed(move || {
        ui.state.with(|state| {
            let files = &state.files;
            let mut tasks: Vec<_> = all_tasks(&files.tasks, &files.shares)
                .filter(|task| peer.as_ref().is_none_or(|peer| &task.peer == peer))
                .cloned()
                .collect();
            tasks.reverse();
            tasks
        })
    });
    view()
        .flex_col()
        .gap(px(12.0))
        .child(pick.and_then(|peer| {
            let send = ui.device_actions().send_files?;
            let device = peer.clone();
            Some(when(
                move || {
                    ui.state.with(|state| {
                        state
                            .devices
                            .iter()
                            .any(|entry| !entry.own && entry.id == peer)
                    })
                },
                move || {
                    let (send, device) = (send.clone(), device.clone());
                    action_row().child(ui_kit::action_button_sm(
                        "发文件",
                        ButtonVariant::Primary,
                        p,
                        move || send(device.clone()),
                    ))
                },
            ))
        }))
        .child(ui_kit::section_block_header("传输记录", p))
        .child(when(
            move || tasks.with(Vec::is_empty),
            move || text("暂无传输记录。").text_color(p.text_3),
        ))
        .child(ui_kit::row_list(p).child(each(
            tasks,
            |task| task.id.clone(),
            move |task, _| {
                task_row(ui, task, p, move |action| {
                    ui.send(crate::node::Action::Files(action))
                })
            },
        )))
        .into_element()
}

#[cfg(not(target_os = "android"))]
fn files_view(ui: Ui, peer: Option<String>) -> AnyElement {
    let p = ui.palette();
    ACTIVE_PALETTE.with(|slot| slot.set(Some(p)));
    let send = move |action| ui.send(crate::node::Action::Files(action));
    let folder = computed(move || ui.state.with(|state| state.files.receive_folder.clone()));
    let receiving = computed(move || ui.state.with(|state| state.files.receiving));
    let access_peer = peer.clone();
    let receive_access = computed(move || {
        ui.state.with(|state| {
            state
                .devices
                .iter()
                .filter(|device| {
                    !device.own && access_peer.as_ref().is_none_or(|peer| &device.id == peer)
                })
                .map(|device| ReceiveAccess {
                    peer: device.id.clone(),
                    name: peer_label(&state.devices, &device.id),
                    allowed: state.files.allowed_peers.contains(&device.id),
                })
                .collect::<Vec<_>>()
        })
    });
    let selections = computed(move || {
        #[cfg(windows)]
        if ui.external_share.with(Option::is_some) {
            return Vec::new();
        }
        ui.state
            .with(|state| state.files.selection.iter().cloned().collect::<Vec<_>>())
    });
    let group_peer = peer.clone();
    let groups = computed(move || {
        ui.state.with(|state| {
            state
                .files
                .shares
                .iter()
                .rev()
                .filter(|group| group_peer.as_ref().is_none_or(|peer| &group.peer == peer))
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let task_peer = peer.clone();
    let tasks = computed(move || {
        ui.state.with(|state| {
            state
                .files
                .tasks
                .iter()
                .rev()
                .filter(|task| task_peer.as_ref().is_none_or(|peer| &task.peer == peer))
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let selection_peer = peer.clone();
    #[cfg(windows)]
    let preparing = Some(
        when(
            move || ui.external_share.with(Option::is_some),
            move || ui_kit::inline_note("正在准备 Explorer 选中的文件…", ui_kit::Tone::Blue, p),
        )
        .into_element(),
    );
    #[cfg(not(windows))]
    let preparing = None::<AnyElement>;
    let title = computed(move || {
        ui.state.with(|state| match &peer {
            Some(peer) => format!("文件 · {}", peer_label(&state.devices, peer)),
            None => "文件传输".to_owned(),
        })
    });
    let standalone = ui
        .route
        .with_untracked(|route| matches!(route, crate::Route::Files(_)));
    let body = view()
        .flex_col()
        .gap(px(14.0))
        .child(dynamic(move || {
            ui_kit::page_header(title.get(), None, None, p).when(standalone, |header| {
                header.sticky().top(px(0.0)).mt(px(-18.0)).mx(move || {
                    px(if ui.devices_home.width.get() < 780.0 {
                        -14.0
                    } else {
                        -28.0
                    })
                })
            })
        }))
        .child(when(ui.developer_debug, move || files_diagnostics(ui, p)))
        .child(
            ui_kit::row_list(p).child(
                ui_kit::row_item(p, false)
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(10.0))
                            .child(icon_view(UiIcon::Upload, 20.0, p.accent))
                            .child(
                                view()
                                    .gap(px(2.0))
                                    .child(
                                        text("将文件或文件夹拖到这里")
                                            .font_weight(FontWeight::SEMIBOLD),
                                    )
                                    .child(
                                        text("选择文件或文件夹，保留文件夹层级。")
                                            .text_color(p.text_2)
                                            .text_size(px(12.0)),
                                    ),
                            ),
                    )
                    .child(
                        action_row()
                            .child(file_picker::button(
                                "选择文件…",
                                file_picker::PickerRequest::files().multiple(true),
                                ui.owner,
                                move |paths| send(Action::Select(paths)),
                                move |error| {
                                    ui.message.set(format!(
                                        "无法打开文件选择窗口：{}",
                                        sanitize_diagnostic_text(&error)
                                    ))
                                },
                            ))
                            .child(file_picker::button(
                                "选择文件夹…",
                                file_picker::PickerRequest::folders().multiple(true),
                                ui.owner,
                                move |paths| send(Action::Select(paths)),
                                move |error| {
                                    ui.message.set(format!(
                                        "无法打开文件夹选择窗口：{}",
                                        sanitize_diagnostic_text(&error)
                                    ))
                                },
                            )),
                    ),
            ),
        )
        .child(preparing)
        .child(each(
            selections,
            |selection| selection.id,
            move |selection, _| selection_controls(ui, selection, p, send, selection_peer.clone()),
        ))
        .child(
            ui_kit::row_list(p)
                .child(
                    ui_kit::row_item(p, true)
                        .child(text("文件接收设置").font_weight(FontWeight::SEMIBOLD))
                        .child(
                            when(receiving, move || {
                                ui_kit::action_button_sm(
                                    "关闭文件接收",
                                    ButtonVariant::Secondary,
                                    p,
                                    move || send(Action::Receive(false)),
                                )
                            })
                            .otherwise(move || {
                                ui_kit::action_button_sm(
                                    "开启文件接收",
                                    ButtonVariant::Secondary,
                                    p,
                                    move || send(Action::Receive(true)),
                                )
                            }),
                        ),
                )
                .child(
                    ui_kit::row_item(p, true)
                        .justify_start()
                        .child(
                            text("允许以下设备发送文件")
                                .text_color(p.text_2)
                                .text_size(px(12.0)),
                        )
                        .child(action_row().child(each(
                            receive_access,
                            |access| access.peer.clone(),
                            move |access, _| {
                                let label = computed(move || access.with(ReceiveAccess::label));
                                dynamic(move || {
                                    ui_kit::action_button_xs(
                                        label.get(),
                                        ButtonVariant::Secondary,
                                        p,
                                        move || send(access.with(ReceiveAccess::toggle)),
                                    )
                                })
                            },
                        ))),
                )
                .child(
                    ui_kit::row_item(p, false)
                        .child(
                            view()
                                .gap(px(4.0))
                                .child(text("接收目录").font_weight(FontWeight::SEMIBOLD))
                                .child(dynamic(move || {
                                    folder.with(|folder| {
                                        folder.clone().map_or_else(
                                            || vec![text("接收目录尚未就绪。").into_element()],
                                            |folder| receive_destination(folder, p, send),
                                        )
                                    })
                                })),
                        )
                        .child(file_picker::button(
                            "选择接收文件夹…",
                            file_picker::PickerRequest::folders().title("选择接收文件夹"),
                            ui.owner,
                            move |paths| match <[PathBuf; 1]>::try_from(paths) {
                                Ok([path]) => {
                                    send(Action::SetReceiveFolder(chosen_directory(path)))
                                }
                                Err(_) => ui.message.set("请选择一个接收文件夹。".into()),
                            },
                            move |error| {
                                ui.message.set(format!(
                                    "无法打开文件夹选择窗口：{}",
                                    sanitize_diagnostic_text(&error)
                                ))
                            },
                        )),
                ),
        )
        .child(ui_kit::section_block_header("传输记录", p))
        .child(when(
            move || groups.with(Vec::is_empty) && tasks.with(Vec::is_empty),
            move || text("暂无传输记录。").text_color(p.text_3),
        ))
        .child(each(
            groups,
            |group| group.id,
            move |group, _| share_group(ui, group, p, send),
        ))
        .child(when(
            move || tasks.with(|tasks| !tasks.is_empty()),
            move || {
                ui_kit::row_list(p).child(each(
                    tasks,
                    |task| task.id.clone(),
                    move |task, _| task_row(ui, task, p, send),
                ))
            },
        ));
    #[cfg(windows)]
    let body = body.on_file_drop(move |event: &element::FileDropEvent| accept_drop(ui, event));
    body.into_element()
}

#[cfg(not(target_os = "android"))]
fn files_diagnostics(ui: Ui, p: UiPalette) -> AnyElement {
    let has_error = computed(move || ui.state.with(|state| state.files.latest_error.is_some()));
    view()
        .gap(px(3.0))
        .px(px(12.0))
        .py(px(8.0))
        .border_1()
        .border_color(p.border)
        .rounded(px(8.0))
        .bg(p.bg_subtle)
        .text_color(p.text_2)
        .text_size(px(11.5))
        .child(text(move || {
            ui.state.with(|state| {
                let (active, total) = state.files.counts();
                let toggle = if state.files.receiving { "开" } else { "关" };
                let rate_label = if active > 0 {
                    format_rate(state.files.active_rate())
                } else {
                    "无活动传输".to_owned()
                };
                format!(
                    "文件传输诊断 · 接收：{toggle} · 活动 {active} / 总 {total} · 速率 {rate_label}"
                )
            })
        }))
        .child(text(move || {
            ui.state.with(|state| {
                let peers = state.files.referenced_peers();
                if peers.is_empty() {
                    return "传输路径：当前无连接".to_owned();
                }
                let routes: Vec<String> = peers
                    .iter()
                    .map(|peer| {
                        let name = peer_label(&state.devices, peer);
                        let route = state.links.peer_route_label(peer, &state.devices);
                        format!("{name} {route}")
                    })
                    .collect();
                format!("传输路径：{}", routes.join(" / "))
            })
        }))
        .child(when(has_error, move || {
            text(move || {
                ui.state.with(|state| {
                    state
                        .files
                        .latest_error
                        .as_ref()
                        .map_or_else(String::new, |error| format!("最近文件错误：{}", error.text))
                })
            })
        }))
        .into_element()
}

#[cfg(feature = "host-runtime")]
#[cfg(not(target_os = "android"))]
fn chosen_directory(path: PathBuf) -> FileReceiveFolder {
    FileReceiveFolder::ChosenDirectory(path)
}
#[cfg(not(feature = "host-runtime"))]
#[cfg(not(target_os = "android"))]
fn chosen_directory(path: PathBuf) -> FileReceiveFolder {
    FileReceiveFolder::ChosenDirectory { path }
}

#[cfg(not(target_os = "android"))]
fn receive_destination(
    folder: Result<(FileReceiveFolder, PathBuf), String>,
    p: UiPalette,
    send: impl Fn(Action) + Copy + 'static,
) -> Vec<AnyElement> {
    let (location, chosen) = match folder {
        Ok((folder, path)) => {
            let (label, chosen) = match folder {
                FileReceiveFolder::SystemDownloads => ("系统下载目录", false),
                _ => ("接收目录", true),
            };
            (format!("{label} · {}", shell_path(&path).display()), chosen)
        }
        Err(error) => (format!("无法读取接收目录：{error}"), true),
    };
    let mut elements = vec![text(location).into_element()];
    if chosen {
        elements.push(task_button("使用系统下载目录", p, move || {
            send(Action::SetReceiveFolder(FileReceiveFolder::SystemDownloads))
        }));
    }
    elements
}

#[cfg(not(target_os = "android"))]
fn selection_controls(
    ui: Ui,
    selection: ReadSignal<SelectionRef>,
    p: UiPalette,
    send: impl Fn(Action) + Copy + 'static,
    peer: Option<String>,
) -> View {
    let id = selection.get_untracked().id;
    let targets = computed(move || {
        ui.state.with(|state| {
            state
                .files
                .targets
                .iter()
                .filter(|target| peer.as_ref().is_none_or(|peer| *target == peer))
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    ui_kit::row_list(p)
        .child(
            ui_kit::row_item(p, true)
                .justify_start()
                .child(dynamic(move || {
                    selection.with(|selection| {
                        selection
                            .names
                            .iter()
                            .cloned()
                            .map(text)
                            .collect::<Vec<_>>()
                    })
                })),
        )
        .child(
            ui_kit::row_item(p, false)
                .justify_start()
                .gap(px(6.0))
                .child(task_button("取消选择", p, move || send(Action::Clear(id))))
                .child(when(
                    move || targets.with(Vec::is_empty),
                    || text("没有可接收文件的设备。"),
                ))
                .child(each(targets, String::clone, move |target, _| {
                    // The row is owned by the exact selection and destination.
                    let peer = target.get_untracked();
                    let label = peer.clone();
                    let label = computed(move || {
                        ui.state
                            .with(|state| format!("发送给 {}", peer_label(&state.devices, &label)))
                    });
                    dynamic(move || {
                        let peer = peer.clone();
                        ui_kit::action_button_sm(
                            label.get(),
                            ButtonVariant::Primary,
                            p,
                            move || {
                                send(Action::Submit {
                                    selection: id,
                                    peer: peer.clone(),
                                })
                            },
                        )
                    })
                })),
        )
}

fn task_row(
    ui: Ui,
    task: ReadSignal<FileTaskStatus>,
    p: UiPalette,
    send: impl Fn(Action) + Copy + 'static,
) -> AnyElement {
    let id = task.get_untracked().id;
    let status_note = computed(move || task.with(task_error));
    let resumed = computed(move || task.with(|task| resumed_text(task.resumed_bytes)));
    #[cfg(not(target_os = "android"))]
    let saved_path =
        computed(move || task.with(|task| task.saved_receive_path().map(PathBuf::from)));
    let actions = computed(move || {
        task.with(|task| {
            let mut actions = Vec::new();
            #[cfg(not(target_os = "android"))]
            if task.saved_receive_path().is_some() {
                return vec![TaskAction::Open(task.directory), TaskAction::OpenParent];
            }
            if task.state == FileState::AwaitingApproval && task.direction == "receive" {
                actions.extend([TaskAction::Approve, TaskAction::Reject]);
            } else if task.state.active() && task.state != FileState::Cancelling {
                actions.push(TaskAction::Cancel);
            }
            actions
        })
    });
    let retained = computed(move || task.with(retained_actions));
    ui_kit::row_item(p, true)
        .flex_col()
        .items_stretch()
        .gap(px(6.0))
        .child(text(move || {
            task.with(|task| {
                #[cfg(target_os = "android")]
                let name = &task.name;
                #[cfg(not(target_os = "android"))]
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
        .child(
            view()
                .self_start()
                .px(px(7.0))
                .py(px(1.0))
                .rounded_full()
                .bg(move || task.with(|task| state_background(task.state, p)))
                .child(
                    text(move || {
                        task.with(|task| ui.state.with(|state| task_progress(task, None, state)))
                    })
                    .text_color(move || task.with(|task| state_color(task.state, p))),
                ),
        )
        .child(dynamic(move || task.with(|task| task_bar(task, p))))
        .child(dynamic(move || status_note.get().map(text)))
        .child(dynamic(move || resumed.get().map(text)))
        .child({
            #[cfg(not(target_os = "android"))]
            {
                dynamic(move || {
                    saved_path.with(|path| {
                        path.as_ref()
                            .map(|path| text(shell_path(path).display().to_string()))
                    })
                })
            }
            #[cfg(target_os = "android")]
            {
                dynamic(move || {
                    task.with(|task| {
                        ui.state
                            .with(|state| android_download_text(task, state))
                            .map(text)
                    })
                })
            }
        })
        .child(when(
            move || actions.with(|a| !a.is_empty()) || retained.with(|a| !a.is_empty()),
            move || {
                action_row()
                    .child(task_controls(ui, id.clone(), actions, p, send))
                    .child(task_controls(ui, id.clone(), retained, p, send))
            },
        ))
        .into_element()
}

#[cfg(not(target_os = "android"))]
fn share_group(
    ui: Ui,
    group: ReadSignal<FileShareStatus>,
    p: UiPalette,
    send: impl Fn(Action) + Copy + 'static,
) -> AnyElement {
    let id = group.get_untracked().id;
    let peer_id = group.get_untracked().peer;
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
    let summary = text(move || {
        group.with(|group| {
            let peer = ui.state.with(|state| peer_label(&state.devices, &group.peer));
            let saved = group.items.iter().filter(|item| {
                matches!(&item.outcome, FileShareItemOutcome::Task { status } if status.receipt.is_some())
            }).count();
            let unit = if group.items.iter().any(|item| item.directory) { "项" } else { "个文件" };
            format!("发给设备 {peer} · 已保存 {saved} / {} {unit}", group.items.len())
        })
    })
    .font_weight(FontWeight::SEMIBOLD);
    ui_kit::row_list(p)
        .child(ui_kit::row_item(p, true).child(summary))
        .child(each(
            items,
            |item| item.entry_id,
            move |item, _| share_item(ui, peer_id.clone(), item, p, send),
        ))
        .child(when(can_cancel, move || {
            ui_kit::row_item(p, false).child(ui_kit::action_button_xs(
                "取消这次发送",
                ButtonVariant::Danger,
                p,
                move || send(Action::CancelShare(id)),
            ))
        }))
        .into_element()
}

#[cfg(not(target_os = "android"))]
fn share_item(
    ui: Ui,
    peer_id: String,
    item: ReadSignal<FileShareItem>,
    p: UiPalette,
    send: impl Fn(Action) + Copy + 'static,
) -> AnyElement {
    let id = item.get_untracked().task_id;
    let error_note = computed(move || item.with(|item| share_item_error(&item.outcome)));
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
    ui_kit::row_sub_item(p, true)
        .flex_col()
        .items_stretch()
        .gap(px(6.0))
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
        .child(
            view()
                .self_start()
                .px(px(7.0))
                .py(px(1.0))
                .rounded_full()
                .bg(move || {
                    item.with(|item| match &item.outcome {
                        FileShareItemOutcome::Task { status } => state_background(status.state, p),
                        FileShareItemOutcome::Queued { .. } => {
                            state_background(FileState::Preparing, p)
                        }
                        _ => state_background(FileState::Failed, p),
                    })
                })
                .child(
                    text(move || {
                        item.with(|item| {
                            ui.state
                                .with(|state| share_item_progress(&item.outcome, &peer_id, state))
                        })
                    })
                    .text_color(move || {
                        item.with(|item| match &item.outcome {
                            FileShareItemOutcome::Task { status } => state_color(status.state, p),
                            FileShareItemOutcome::Queued { .. } => {
                                state_color(FileState::Preparing, p)
                            }
                            _ => state_color(FileState::Failed, p),
                        })
                    }),
                ),
        )
        .child(dynamic(move || {
            item.with(|item| match &item.outcome {
                FileShareItemOutcome::Task { status } => Some(task_bar(status, p)),
                _ => None,
            })
        }))
        .child(dynamic(move || resumed.get().map(text)))
        .child(dynamic(move || error_note.get().map(text)))
        .child(when(
            move || actions.with(|a| !a.is_empty()),
            move || action_row().child(task_controls(ui, id.clone(), actions, p, send)),
        ))
        .into_element()
}

fn task_progress(
    task: &FileTaskStatus,
    fallback_peer: Option<&str>,
    state: &crate::node::Snapshot,
) -> String {
    let rate = state.files.rate_for(&task.id);
    let route = show_task_route(task.state).then(|| {
        let target = if task.peer.is_empty() {
            fallback_peer.unwrap_or("")
        } else {
            task.peer.as_str()
        };
        state.links.peer_route_label(target, &state.devices)
    });
    format_task_progress(task, rate, route.as_deref())
}

#[cfg(not(target_os = "android"))]
fn share_item_progress(
    outcome: &FileShareItemOutcome,
    peer_id: &str,
    state: &crate::node::Snapshot,
) -> String {
    match outcome {
        FileShareItemOutcome::Queued { waiting_for_slot } => {
            if *waiting_for_slot {
                "等待传输位置".into()
            } else {
                "等待发送".into()
            }
        }
        FileShareItemOutcome::InvalidSource { detail } => {
            format!("无法读取 · {}", sanitize_diagnostic_text(detail))
        }
        FileShareItemOutcome::NotStarted { .. } => "已取消 · 未开始".into(),
        FileShareItemOutcome::FailedToStart { .. } => "发送失败 · 未开始".into(),
        FileShareItemOutcome::Task { status } => task_progress(status, Some(peer_id), state),
    }
}

#[cfg(any(test, feature = "host-runtime"))]
fn share_item_diagnostic_error(outcome: &FileShareItemOutcome) -> Option<String> {
    match outcome {
        FileShareItemOutcome::InvalidSource { detail } => Some(format!(
            "源文件不可读 · {}",
            sanitize_diagnostic_text(detail)
        )),
        _ => share_item_error(outcome),
    }
}

fn share_item_error(outcome: &FileShareItemOutcome) -> Option<String> {
    match outcome {
        FileShareItemOutcome::FailedToStart { reason } => {
            Some(sanitize_diagnostic_text(&reason.to_string()))
        }
        FileShareItemOutcome::Task { status } => task_error(status),
        FileShareItemOutcome::Queued { .. }
        | FileShareItemOutcome::InvalidSource { .. }
        | FileShareItemOutcome::NotStarted { .. } => None,
    }
}

fn show_task_route(state: FileState) -> bool {
    state.active()
        || matches!(
            state,
            FileState::Paused | FileState::ResultUnconfirmed | FileState::NotSent
        )
}

fn format_task_progress(task: &FileTaskStatus, rate: Option<u64>, route: Option<&str>) -> String {
    let mut parts = vec![format!(
        "{} · {} / {} 字节",
        task_state(task.state),
        task.bytes,
        task.size
    )];
    if task.state.active()
        && let Some(bytes_per_sec) = rate
    {
        parts.push(format_rate(bytes_per_sec));
    }
    if let Some(route) = route
        && !route.is_empty()
    {
        parts.push(route.to_owned());
    }
    parts.join(" · ")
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
        FileError::ResultUnconfirmed if task.state == FileState::Paused => {
            Some("接收端可能已保存，请核查原任务的结果。".into())
        }
        FileError::NotSent | FileError::ResultUnconfirmed => None,
        FileError::SaveFailed => Some("保存失败".into()),
        FileError::SourceFailed if task.state == FileState::Paused => {
            Some("无法读取原文件，请重新选择。".into())
        }
        FileError::IntegrityMismatch if task.state == FileState::Paused => {
            Some("内容与原文件不一致，请重新选择。".into())
        }
        FileError::Interrupted if task.state == FileState::Paused => {
            Some("暂时联系不到接收设备。".into())
        }
        FileError::RestartRequired => Some("接收端已清理半文件。请从头发送。".into()),
        FileError::UnknownTask if task.state == FileState::Paused => {
            Some("接收端无法核对原任务。".into())
        }
        FileError::Busy if task.state == FileState::Paused => {
            Some("传输位置已满，请稍后继续。".into())
        }
        FileError::Rejected if task.state == FileState::NotSent => Some("没有发送权限".into()),
        FileError::AccessRevoked => Some("文件访问权限已撤销".into()),
        FileError::ServiceDisabled => Some("文件服务已关闭".into()),
        error => Some(sanitize_diagnostic_text(&error.to_string())),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum TaskAction {
    #[cfg(not(target_os = "android"))]
    Open(bool),
    #[cfg(not(target_os = "android"))]
    OpenParent,
    Approve,
    Reject,
    Cancel,
    ClearPartial,
    CheckSaved,
    Continue,
    #[cfg(any(not(target_os = "android"), feature = "host-runtime"))]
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
        // The source is retired. Remove only this task, never cancel its siblings.
        if task.error == Some(FileError::RestartRequired) && task.state == FileState::Paused {
            return vec![TaskAction::Abandon];
        }
        if task.can_check_saved
            && matches!(task.state, FileState::Paused | FileState::ResultUnconfirmed)
        {
            actions.push(TaskAction::CheckSaved);
        } else if task.state == FileState::Paused {
            if matches!(
                task.error,
                Some(FileError::SourceFailed | FileError::IntegrityMismatch)
            ) {
                #[cfg(any(not(target_os = "android"), feature = "host-runtime"))]
                if !task.directory || !cfg!(target_os = "android") {
                    actions.push(TaskAction::Reselect(task.directory));
                }
                actions.push(TaskAction::CheckOriginal);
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
    #[cfg_attr(
        all(target_os = "android", not(feature = "host-runtime")),
        allow(unused_variables)
    )]
    ui: Ui,
    id: String,
    actions: Memo<Vec<TaskAction>>,
    p: UiPalette,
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
                #[cfg(not(target_os = "android"))]
                TaskAction::Open(directory) => task_button(
                    if directory {
                        "打开文件夹"
                    } else {
                        "打开文件"
                    },
                    p,
                    move || open_saved_path(ui, id.clone(), false),
                ),
                #[cfg(not(target_os = "android"))]
                TaskAction::OpenParent => task_button("打开所在目录", p, move || {
                    open_saved_path(ui, id.clone(), true)
                }),
                TaskAction::Approve | TaskAction::Reject => {
                    let approve = action == TaskAction::Approve;
                    task_button(
                        if approve {
                            "接收文件"
                        } else {
                            "拒绝文件"
                        },
                        p,
                        move || {
                            send(Action::Decide {
                                task: id.clone(),
                                approve,
                            })
                        },
                    )
                }
                TaskAction::Cancel => {
                    task_button("取消传输", p, move || send(Action::Cancel(id.clone())))
                }
                TaskAction::ClearPartial => task_button("清理半文件", p, move || {
                    send(Action::ClearPartial(id.clone()))
                }),
                TaskAction::CheckSaved => task_button("核查保存结果", p, move || {
                    send(Action::CheckResult(id.clone()))
                }),
                TaskAction::Continue => task_button("继续", p, move || {
                    send(Action::Continue {
                        task: id.clone(),
                        source: None,
                    })
                }),
                #[cfg(all(target_os = "android", feature = "host-runtime"))]
                TaskAction::Reselect(_) => task_button("重新选择源文件…", p, move || {
                    crate::device_services_v3::android_reselect_file(id.clone(), ui.message)
                }),
                #[cfg(not(target_os = "android"))]
                TaskAction::Reselect(directory) => {
                    ACTIVE_PALETTE.with(|slot| slot.set(Some(p)));
                    file_picker::button(
                        "重新选择源文件…",
                        if directory {
                            file_picker::PickerRequest::folders()
                        } else {
                            file_picker::PickerRequest::files()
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
                        move |error| {
                            ui.message.set(format!(
                                "无法打开文件选择窗口：{}",
                                sanitize_diagnostic_text(&error)
                            ))
                        },
                    )
                }
                TaskAction::CheckOriginal => task_button("核对原任务", p, move || {
                    send(Action::CheckResult(id.clone()))
                }),
                TaskAction::Abandon => {
                    task_button("放弃", p, move || send(Action::Abandon(id.clone())))
                }
                TaskAction::Remove => {
                    task_button("移除记录", p, move || send(Action::Abandon(id.clone())))
                }
            }
        },
    )
}

#[cfg(any(not(target_os = "android"), test))]
fn format_open_saved_error(open_parent: bool, error: &str) -> String {
    let label = if open_parent {
        "所在目录"
    } else {
        "文件"
    };
    format!("无法打开{label}：{}", file_action_error(error))
}

#[cfg(not(target_os = "android"))]
fn open_saved_path(ui: Ui, task: String, open_parent: bool) {
    ui.owner.run(|| {
        spawn(async move {
            let (reply, path) = oneshot::channel();
            ui.send(crate::node::Action::Files(Action::SavedPath {
                task,
                reply,
            }));
            let result = match path.await {
                Ok(Ok(path)) => {
                    let target = if open_parent {
                        parent_open_target(&path)
                    } else {
                        shell_path(&path)
                    };
                    element::open_path(target).await
                }
                Ok(Err(error)) => Err(error.to_string()),
                Err(_) => Err("无法读取本机任务。".into()),
            };
            if let Err(error) = result {
                ui.message.set(format_open_saved_error(open_parent, &error));
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_receive_access_button_labels_and_actions_match_current_permission() {
        let mut access = ReceiveAccess {
            peer: "peer-1".into(),
            name: "设备 A".into(),
            allowed: false,
        };
        assert_eq!(access.label(), "允许 设备 A 发送文件");
        assert!(matches!(access.toggle(), Action::Access(peer, true) if peer == "peer-1"));

        access.allowed = true;
        assert_eq!(access.label(), "禁止 设备 A 发送文件");
        assert!(matches!(access.toggle(), Action::Access(peer, false) if peer == "peer-1"));
    }

    fn sample_task(id: &str, state: FileState, bytes: u64, size: u64) -> FileTaskStatus {
        FileTaskStatus {
            id: id.into(),
            direction: "send".into(),
            peer: "peer-1".into(),
            name: "archive.bin".into(),
            directory: false,
            size,
            bytes,
            state,
            attempts: 1,
            resumed_bytes: 0,
            receipt: None,
            local_path: None,
            error: None,
            can_check_saved: false,
            transport: None,
        }
    }

    #[test]
    fn retiring_a_share_item_keeps_completed_siblings_independent() {
        let mut paused = sample_task("a", FileState::Paused, 512, 2048);
        paused.error = Some(FileError::RestartRequired);
        let saved = sample_task("b", FileState::Complete, 2048, 2048);
        assert!(retained_actions(&paused) == [TaskAction::Abandon]);
        assert!(retained_actions(&saved) == [TaskAction::Remove]);
        paused.direction = "receive".into();
        assert!(retained_actions(&paused) == [TaskAction::ClearPartial]);
    }

    #[cfg(any(not(target_os = "android"), feature = "host-runtime"))]
    #[test]
    fn reselect_is_for_paused_sends_and_never_preempts_a_receipt_check() {
        let mut task = sample_task("original", FileState::Paused, 512, 2048);
        for error in [FileError::SourceFailed, FileError::IntegrityMismatch] {
            task.error = Some(error);
            let actions = retained_actions(&task);
            assert!(actions.contains(&TaskAction::Reselect(false)));
            assert!(!actions.contains(&TaskAction::Continue));
        }
        task.can_check_saved = true;
        for state in [FileState::Paused, FileState::ResultUnconfirmed] {
            task.state = state;
            let actions = retained_actions(&task);
            assert!(actions.contains(&TaskAction::CheckSaved));
            assert!(!actions.contains(&TaskAction::Reselect(false)));
        }
        task.state = FileState::Paused;
        task.can_check_saved = false;
        task.direction = "receive".into();
        assert!(!retained_actions(&task).contains(&TaskAction::Reselect(false)));
    }

    #[cfg(feature = "host-runtime")]
    #[tokio::test]
    async fn picker_hands_each_document_to_its_own_intent_or_cancels() {
        use miocube_native::native_client::EndpointId;

        let mut key = [0x66; 32];
        key[0] = 0x58;
        let peer = EndpointId::from_bytes(&key).unwrap();
        let (first, new_file) = oneshot::channel();
        let (second, replacement) = oneshot::channel();
        let send = FilePick::Send(peer).receive(new_file);
        let reselect = FilePick::Reselect("original".into()).receive(replacement);
        second.send(Ok("replacement")).unwrap();
        first.send(Ok("new")).unwrap();
        assert!(matches!(send.await, Ok((FilePick::Send(id), "new")) if id == peer));
        assert!(matches!(
            reselect.await,
            Ok((FilePick::Reselect(id), "replacement")) if id == "original"
        ));

        let (cancel, result) = oneshot::channel::<Result<(), String>>();
        cancel.send(Err("已取消文件选择。".into())).unwrap();
        let intent = FilePick::Reselect("original".into());
        assert!(matches!(intent.receive(result).await, Err(error) if error == "已取消文件选择。"));
        let (host, result) = oneshot::channel::<Result<(), String>>();
        drop(host);
        assert!(
            FilePick::Reselect("original".into())
                .receive(result)
                .await
                .is_err()
        );
    }

    #[test]
    fn rate_tracker_computes_rolling_rate_handles_stall_and_resets_on_retry() {
        let mut tracker = RateTracker::default();
        let t0 = Instant::now();

        let initial = tracker.update(t0, &[("t1", FileState::Transferring, 0)]);
        assert!(initial.is_empty(), "single sample has no time span");

        let at_2s = tracker.update(
            t0 + Duration::from_secs(2),
            &[("t1", FileState::Transferring, 2 * 1024 * 1024)],
        );
        assert_eq!(at_2s.get("t1"), Some(&(1024 * 1024)));

        // Stalled transfer drops to 0 B/s once the rolling window passes without new bytes.
        let stalled = tracker.update(
            t0 + Duration::from_secs(10),
            &[("t1", FileState::Transferring, 2 * 1024 * 1024)],
        );
        assert_eq!(stalled.get("t1"), Some(&0));

        // Byte regression (retry from smaller offset) resets history cleanly instead of underflowing.
        let retry_start = tracker.update(
            t0 + Duration::from_secs(12),
            &[("t1", FileState::Transferring, 512 * 1024)],
        );
        assert!(!retry_start.contains_key("t1"));
        let retry_next = tracker.update(
            t0 + Duration::from_secs(14),
            &[("t1", FileState::Transferring, 1536 * 1024)],
        );
        assert_eq!(retry_next.get("t1"), Some(&(512 * 1024)));

        // Non-active task is pruned from tracker.
        let paused = tracker.update(
            t0 + Duration::from_secs(16),
            &[("t1", FileState::Paused, 1536 * 1024)],
        );
        assert!(paused.is_empty());
    }

    #[test]
    fn format_rate_scales_units_cleanly() {
        assert_eq!(format_rate(0), "0 B/s");
        assert_eq!(format_rate(512), "512 B/s");
        assert_eq!(format_rate(2048), "2.0 KB/s");
        assert_eq!(format_rate(3 * 1024 * 1024 / 2), "1.50 MB/s");
        assert_eq!(format_rate(2 * 1024 * 1024 * 1024), "2.00 GB/s");
    }

    #[test]
    fn parent_open_target_strips_verbatim_prefix_and_returns_parent() {
        let parent = parent_open_target(Path::new("/tmp/downloads/report.pdf"));
        assert_eq!(parent, PathBuf::from("/tmp/downloads"));
    }

    #[test]
    fn format_task_progress_includes_rate_and_route_when_active() {
        let active = sample_task("t1", FileState::Transferring, 1024, 4096);
        assert_eq!(
            format_task_progress(&active, Some(2 * 1024 * 1024), Some("直连 2.5 ms")),
            "传输中 · 1024 / 4096 字节 · 2.00 MB/s · 直连 2.5 ms"
        );

        let paused = sample_task("t1", FileState::Paused, 1024, 4096);
        assert_eq!(
            format_task_progress(&paused, Some(2 * 1024 * 1024), Some("当前无连接")),
            "已暂停 · 1024 / 4096 字节 · 当前无连接"
        );

        let done = sample_task("t1", FileState::Complete, 4096, 4096);
        assert_eq!(
            format_task_progress(&done, None, None),
            "已保存 · 4096 / 4096 字节"
        );
    }

    #[test]
    fn newer_share_error_is_never_shadowed_by_older_task_error_and_vice_versa() {
        let mut paused_task = sample_task("old-paused", FileState::Paused, 1024, 4096);
        paused_task.error = Some(FileError::Interrupted);

        let initial = Snapshot::for_test(
            true,
            vec!["peer-1".into()],
            Vec::new(),
            vec![paused_task.clone()],
            BTreeMap::new(),
        );
        assert_eq!(
            initial.latest_error.as_ref().map(|e| e.text.as_str()),
            Some("暂时联系不到接收设备。")
        );

        // New grouped share InvalidSource appears while old paused task remains in `self.tasks`.
        let invalid_share = FileShareStatus {
            id: 2,
            peer: "peer-1".into(),
            items: vec![FileShareItem {
                entry_id: 1,
                task_id: "share-bad".into(),
                name: "bad.bin".into(),
                size: 0,
                directory: false,
                outcome: FileShareItemOutcome::InvalidSource {
                    detail: "permission denied token=RAW_SECRET".into(),
                },
            }],
        };
        let mut after_invalid = Snapshot::for_test(
            true,
            vec!["peer-1".into()],
            vec![invalid_share.clone()],
            vec![paused_task.clone()],
            BTreeMap::new(),
        );
        after_invalid.sync_error_from(&initial);
        assert_eq!(
            after_invalid.latest_error.as_ref().map(|e| e.text.as_str()),
            Some("源文件不可读 · permission denied token=[已隐藏]")
        );

        // Even newer share FailedToStart overrides the previous InvalidSource.
        let failed_share = FileShareStatus {
            id: 3,
            peer: "peer-1".into(),
            items: vec![FileShareItem {
                entry_id: 1,
                task_id: "share-fail".into(),
                name: "next.bin".into(),
                size: 128,
                directory: false,
                outcome: FileShareItemOutcome::FailedToStart {
                    reason: FileError::ServiceDisabled,
                },
            }],
        };
        let mut after_failed = Snapshot::for_test(
            true,
            vec!["peer-1".into()],
            vec![invalid_share.clone(), failed_share.clone()],
            vec![paused_task.clone()],
            BTreeMap::new(),
        );
        after_failed.sync_error_from(&after_invalid);
        assert_eq!(
            after_failed.latest_error.as_ref().map(|e| e.text.as_str()),
            Some(FileError::ServiceDisabled.to_string().as_str())
        );

        // Subsequently, the old paused task changes error -> RestartRequired must now win!
        let mut restart_task = paused_task;
        restart_task.error = Some(FileError::RestartRequired);
        let mut after_restart = Snapshot::for_test(
            true,
            vec!["peer-1".into()],
            vec![invalid_share, failed_share],
            vec![restart_task],
            BTreeMap::new(),
        );
        after_restart.sync_error_from(&after_failed);
        assert_eq!(
            after_restart.latest_error.as_ref().map(|e| e.text.as_str()),
            Some("接收端已清理半文件。请从头发送。")
        );
    }

    #[test]
    fn open_saved_error_sanitizes_secrets() {
        let formatted = format_open_saved_error(
            false,
            "open failed token=SECRET_TOK miocube://invite/SECRET_URI",
        );
        assert!(formatted.starts_with("无法打开文件："));
        assert!(!formatted.contains("SECRET_TOK"));
        assert!(!formatted.contains("SECRET_URI"));
        assert!(formatted.contains("token=[已隐藏]"));
        assert!(formatted.contains("[已隐藏链接]"));

        let parent = format_open_saved_error(true, "Authorization: Bearer TOPSECRET");
        assert!(parent.starts_with("无法打开所在目录："));
        assert!(!parent.contains("TOPSECRET"));
        assert!(parent.contains("Authorization: [已隐藏]"));
    }
}

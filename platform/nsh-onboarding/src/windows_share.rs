//! Windows activation stays in its COM apartment until the node owns its sources.
use std::{
    path::PathBuf,
    sync::{Mutex, mpsc},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use windows::{
    ApplicationModel::{
        Activation::{ActivationKind, ShareTargetActivatedEventArgs},
        AppInstance,
        DataTransfer::{ShareTarget::ShareOperation, StandardDataFormats},
        Package,
    },
    Storage::{
        CreationCollisionOption, IStorageItem, StorageFile, StorageFolder, StorageItemTypes,
    },
    Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
    core::{HSTRING, Interface},
};

use crate::{launch::LaunchConfig, windows_share_ipc as ipc};

static RESERVED_RECEIVER: Mutex<Option<ipc::Server>> = Mutex::new(None);

/// Reserve the local share receiver for the active profile before NSH decides
/// whether this launch is its UI owner or a second instance. Returns true after
/// handing off a share to the running host; that process must exit without
/// entering NSH.
pub fn prepare_launch(launch: &LaunchConfig) -> Result<bool, String> {
    let profile_name = launch.profile_name();
    let data_dir = launch
        .profile
        .as_ref()
        .map(|profile| profile.path.as_path());
    let host_only = launch.host_only || launch.profile.is_some();
    if !launch.share_paths.is_empty() {
        let paths = normalize_share_paths(&launch.share_paths)?;
        let request = ipc::Request { paths };
        let executable = std::env::current_exe().map_err(|e| e.to_string())?;
        ipc::submit_for_profile(
            &request,
            profile_name,
            Some(ipc::HostLaunch {
                executable: executable.as_path(),
                data_dir,
                host: launch.share_host(),
            }),
        )?;
        return Ok(true);
    }
    match ipc::Server::create_for_profile(profile_name) {
        Ok(server) => {
            *RESERVED_RECEIVER
                .lock()
                .expect("share receiver reservation") = Some(server);
            if !host_only {
                // The cold owner starts the UI concurrently, as in the proven
                // cold path. NSH must not terminate a warm share's worker.
                std::thread::Builder::new()
                    .name("miocube-share-activation".into())
                    .spawn(|| {
                        if let Err(error) = handle_activation(false) {
                            nsh_platform_windows::debug_output(&error);
                        }
                    })
                    .map_err(|e| e.to_string())?;
            }
            Ok(false)
        }
        Err(error) if matches!(error.code().0 as u32, 0x80070005 | 0x800700E7) => {
            // Windows can report ACCESS_DENIED for FIRST_PIPE_INSTANCE or
            // PIPE_BUSY when the sole allowed instance already exists.
            if host_only {
                return Ok(false);
            }
            std::thread::Builder::new()
                .name("miocube-share-activation".into())
                .spawn(|| handle_activation(true))
                .map_err(|e| e.to_string())?
                .join()
                .map_err(|_| "系统分享处理线程已退出".to_owned())?
        }
        Err(error) => Err(error.to_string()),
    }
}

fn normalize_share_paths(paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let cwd = std::env::current_dir().map_err(|e| format!("无法读取当前工作目录：{e}"))?;
    Ok(paths
        .iter()
        .map(|path| {
            if path.is_absolute() {
                path.clone()
            } else {
                cwd.join(path)
            }
        })
        .collect())
}

pub struct IncomingSelection {
    pub(crate) temporary_owner: Option<[u8; 16]>,
    pub paths: Vec<PathBuf>,
}

/// A local pathless-source cache, held until the node has opened every source.
/// The file-transfer sources retain their read handles with FILE_SHARE_DELETE.
struct TemporarySource {
    path: PathBuf,
}

impl TemporarySource {
    fn base() -> Result<PathBuf, String> {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .map(|p| p.join("MioCube").join("ShareSources"))
            .ok_or_else(|| "无法取得本机临时来源目录".into())
    }

    fn new() -> Result<Self, String> {
        let base = Self::base()?;
        std::fs::create_dir_all(&base).map_err(|e| e.to_string())?;
        let token = format!(
            "{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| e.to_string())?
                .as_nanos()
        );
        let path = base.join(&token);
        std::fs::create_dir(&path).map_err(|e| e.to_string())?;
        Ok(Self { path })
    }
}

impl Drop for TemporarySource {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub fn start_receiver(worker: &'static crate::node::Worker) -> Result<(), String> {
    let mut server = RESERVED_RECEIVER
        .lock()
        .expect("share receiver reservation")
        .take()
        .ok_or_else(|| "此进程没有文件分享入口".to_owned())?;
    std::thread::Builder::new()
        .name("miocube-share-handoff".into())
        .spawn(move || {
            server.serve_with_temporary_sources(
                || worker.share_host(),
                || {
                    let state = worker.state.lock().expect("onboarding view state");
                    if state.stage != crate::node::Stage::Ready
                        || state.runtime_mode.is_service_attached()
                    {
                        return Err("请先上线并在独立模式下分享临时文件。".into());
                    }
                    Ok(state.scope.share_owner())
                },
                |request, temporary_owner, requested_host| {
                    let incoming = IncomingSelection {
                        paths: request.paths,
                        temporary_owner,
                    };
                    let (done, result) = mpsc::channel();
                    worker
                        .submit(
                            worker.observed_scope(),
                            crate::node::Action::ExternalShare(incoming, requested_host, done),
                        )
                        .map_err(|_| "MioCube 节点已退出".to_owned())?;
                    result
                        .recv_timeout(Duration::from_secs(55))
                        .map_err(|e| format!("节点未接管分享：{e}"))?
                },
            )
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Returns true when this launch completed the Windows share contract.
fn handle_activation(foreground: bool) -> Result<bool, String> {
    // SAFETY: activation lives on this dedicated MTA for its complete lifetime.
    unsafe { RoInitialize(RO_INIT_MULTITHREADED).map_err(|e| e.to_string())? };
    let result = activate(foreground);
    unsafe { RoUninitialize() };
    result
}

fn activate(foreground: bool) -> Result<bool, String> {
    if Package::Current().is_err() {
        return Ok(false);
    }
    let args = match AppInstance::GetActivatedEventArgs() {
        Ok(args) => args,
        Err(error) if error.code().0 as u32 == 0x80004003 => return Ok(false),
        Err(error) => return Err(error.to_string()),
    };
    let kind = args.Kind().map_err(|e| e.to_string())?;
    if kind != ActivationKind::ShareTarget {
        return Ok(false);
    }
    let activation: ShareTargetActivatedEventArgs = args.cast().map_err(|e| e.to_string())?;
    let operation = activation.ShareOperation().map_err(|e| e.to_string())?;
    let result = handoff(&operation, foreground);
    match result {
        Ok(()) => operation
            .ReportCompleted()
            .map(|_| true)
            .map_err(|e| e.to_string()),
        Err(error) => {
            let _ = operation.ReportError(&HSTRING::from(&error));
            Err(error)
        }
    }
}

fn handoff(operation: &ShareOperation, foreground: bool) -> Result<(), String> {
    operation.ReportStarted().map_err(|e| e.to_string())?;
    let data = operation.Data().map_err(|e| e.to_string())?;
    if !data
        .Contains(&StandardDataFormats::StorageItems().map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?
    {
        return Err("此次分享没有文件或文件夹".into());
    }
    let items = data
        .GetStorageItemsAsync()
        .and_then(|op| op.join())
        .map_err(|e| e.to_string())?;
    let mut paths = Vec::new();
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let launch = || {
        foreground.then_some(ipc::HostLaunch {
            executable: executable.as_path(),
            data_dir: None,
            host: ipc::ShareHost::Default,
        })
    };
    let mut temporary = None;
    let mut permit = None;
    for index in 0..items.Size().map_err(|e| e.to_string())? {
        let item = items.GetAt(index).map_err(|e| e.to_string())?;
        let path = item.Path().map_err(|e| e.to_string())?;
        if !path.is_empty() {
            paths.push(PathBuf::from(path.to_os_string()));
        } else {
            if temporary.is_none() {
                permit = Some(ipc::preflight_temporary_sources(None, launch())?);
                temporary = Some(TemporarySource::new()?);
            }
            let source = temporary.as_ref().expect("temporary source installed");
            let folder = source.path.join(index.to_string());
            std::fs::create_dir(&folder).map_err(|e| e.to_string())?;
            let destination =
                StorageFolder::GetFolderFromPathAsync(&HSTRING::from(folder.as_os_str()))
                    .and_then(|op| op.join())
                    .map_err(|e| e.to_string())?;
            paths.push(copy_item(&item, &destination).map_err(|e| e.to_string())?);
        }
    }
    let request = ipc::Request { paths };
    let result = match permit {
        Some(permit) => ipc::submit_temporary_for_profile(&request, None, launch(), permit),
        None => ipc::submit_for_profile(&request, None, launch()),
    }
    .and_then(|()| operation.ReportDataRetrieved().map_err(|e| e.to_string()));
    drop(temporary);
    result
}

fn copy_item(item: &IStorageItem, destination: &StorageFolder) -> windows::core::Result<PathBuf> {
    if item.IsOfType(StorageItemTypes::Folder)? {
        let source: StorageFolder = item.cast()?;
        let target = destination
            .CreateFolderAsync(&item.Name()?, CreationCollisionOption::FailIfExists)?
            .join()?;
        let children = source.GetItemsAsyncOverloadDefaultStartAndCount()?.join()?;
        for index in 0..children.Size()? {
            copy_item(&children.GetAt(index)?, &target)?;
        }
        Ok(PathBuf::from(target.Path()?.to_os_string()))
    } else {
        let source: StorageFile = item.cast()?;
        let target = source
            .CopyOverloadDefaultNameAndOptions(destination)?
            .join()?;
        Ok(PathBuf::from(target.Path()?.to_os_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Storage::{StreamedFileDataRequestedHandler, Streams::DataWriter};

    #[test]
    fn pathless_storage_file_is_copied_and_opened_before_source_release() {
        const CONTENTS: &[u8] = b"MioCube-220 pathless source\nstream-owned-220-20261129\n";
        unsafe { RoInitialize(RO_INIT_MULTITHREADED).unwrap() };
        let provider = StreamedFileDataRequestedHandler::new(|request| {
            let request = request.ok()?;
            let writer = DataWriter::CreateDataWriter(request)?;
            writer.WriteBytes(CONTENTS)?;
            writer.StoreAsync()?.join()?;
            writer.DetachStream()?;
            request.Close()
        });
        let file = StorageFile::CreateStreamedFileAsync(
            &HSTRING::from("MioCube-220-pathless-来源.txt"),
            &provider,
            None,
        )
        .unwrap()
        .join()
        .unwrap();
        assert!(file.Path().unwrap().is_empty());
        let directory = TemporarySource::new().unwrap();
        let destination =
            StorageFolder::GetFolderFromPathAsync(&HSTRING::from(directory.path.as_os_str()))
                .unwrap()
                .join()
                .unwrap();
        let item = file.cast::<IStorageItem>().unwrap();
        let copied = copy_item(&item, &destination).unwrap();
        assert_eq!(copied.file_name().unwrap(), "MioCube-220-pathless-来源.txt");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let selection = runtime
            .block_on(miocube_native::native_client::OwnedFileSelection::open(
                vec![copied.clone()],
            ))
            .unwrap();
        assert!(selection.source_error().is_none());
        drop(item);
        drop(file);
        drop(provider);
        assert_eq!(std::fs::read(&copied).unwrap(), CONTENTS);
        assert_eq!(CONTENTS.len(), 54);
        drop(selection);
        drop(destination);
        drop(directory);
        unsafe { RoUninitialize() };
    }
}

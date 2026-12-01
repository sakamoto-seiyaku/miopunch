//! Native filesystem adapter for the shared file operation. No file bytes pass
//! through a host control response; the node reads, streams and saves them.
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    sync::{Arc, Mutex},
    time::Duration,
};

use iroh::EndpointAddr;
use sha2::{Digest, Sha256};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
};

use crate::{
    data_stream::{CHUNK_BYTES, DataStream},
    file_transfer::{
        self, ACTIVE_TASKS, FileError, FileFuture, FileOffer, FileReceipt, FileRequest, FileSink,
        FileSource, FileTaskStatus, FileTasks, FileUpload, NameUnits, PartialFile, Reply,
        SendError, SendProgress, SendStream,
    },
    native_member_services::{MemberService, PeerDials, ServiceTransport},
    resources::ResourceEndpoint,
};

mod share;
mod tree;
mod tree_fs;
use tree::{Outgoing, TreeSink};
pub use share::{FileShareItem, FileShareItemOutcome, FileShareStatus, OwnedFileSelection};

pub struct FileSelection {
    pub(crate) name: String,
    pub(crate) size: u64,
    pub(crate) source: NativeSource,
}

impl FileSelection {
    /// Capture the selected file object now. Later opens of its old path
    /// may refer to another selection, especially during a retry.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, FileError> {
        let path = path.as_ref();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| file_transfer::is_basename(name))
            .ok_or(FileError::InvalidFile)?
            .to_owned();
        let mut options = tokio::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
        let file = options
            .open(path)
            .await
            .map_err(|_| FileError::SourceFailed)?;
        let metadata = file.metadata().await.map_err(|_| FileError::SourceFailed)?;
        if !metadata.is_file() {
            return Err(FileError::SourceFailed);
        }
        let size = metadata.len();
        Ok(Self {
            name,
            size,
            source: NativeSource { file, size },
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    #[cfg(windows)]
    pub fn path_from_drop(uri: &str) -> Option<PathBuf> {
        url::Url::parse(uri).ok()?.to_file_path().ok()
    }
}

pub(crate) struct NativeSource {
    file: File,
    size: u64,
}

impl FileSource for NativeSource {
    fn read_at(&mut self, offset: u64, length: usize) -> FileFuture<'_, Vec<u8>> {
        Box::pin(async move {
            if offset + length as u64 == self.size
                && self
                    .file
                    .metadata()
                    .await
                    .map_err(|_| FileError::SourceFailed)?
                    .len()
                    != self.size
            {
                return Err(FileError::SourceFailed);
            }
            self.file
                .seek(io::SeekFrom::Start(offset))
                .await
                .map_err(|_| FileError::SourceFailed)?;
            let mut bytes = vec![0; length];
            self.file
                .read_exact(&mut bytes)
                .await
                .map_err(|_| FileError::SourceFailed)?;
            Ok(bytes)
        })
    }
}

struct NativeSink {
    file: Option<File>,
    directory: PathBuf,
    temporary: Option<PathBuf>,
    basename: String,
    max_name: usize,
    saved: Option<PathBuf>,
}
impl NativeSink {
    async fn new(directory: &Path, offer: &FileOffer) -> Result<Self, FileError> {
        if !native_basename(&offer.name) {
            return Err(FileError::SaveFailed);
        }
        let temporary =
            directory.join(format!(".miopunch-{:032x}.partial", rand::random::<u128>()));
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let file = options
            .open(&temporary)
            .await
            .map_err(|_| FileError::SaveFailed)?;
        let max_name = native_name_limit(&file);
        let mut sink = Self {
            file: Some(file),
            directory: directory.to_owned(),
            temporary: Some(temporary),
            basename: offer.name.clone(),
            max_name: 0,
            saved: None,
        };
        match max_name {
            Ok(limit) if NATIVE_NAME_UNITS.len(&offer.name) <= limit => sink.max_name = limit,
            _ => {
                sink.abort().await?;
                return Err(FileError::SaveFailed);
            }
        }
        Ok(sink)
    }

    fn remove_partial(&mut self) -> io::Result<()> {
        if let Some(path) = &self.temporary {
            match std::fs::remove_file(path) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(error),
            }
            self.temporary = None;
        }
        Ok(())
    }

    async fn abort(&mut self) -> Result<(), FileError> {
        if let Some(file) = self.file.take() {
            // Join a cancelled Tokio filesystem operation before closing its
            // Windows handle and deleting the private partial.
            drop(file.into_std().await);
        }
        self.remove_partial().map_err(|_| FileError::SaveFailed)
    }

    fn publish(&mut self) -> Result<String, FileError> {
        let temporary = self.temporary.as_ref().ok_or(FileError::SaveFailed)?;
        let mut published = None;
        for name in file_transfer::saved_names(&self.basename, self.max_name, NATIVE_NAME_UNITS) {
            let destination = self.directory.join(&name);
            match crate::native_files::publish_file(temporary, &destination) {
                Ok(()) => {
                    published = Some((name, destination));
                    break;
                }
                Err(error) if name_occupied(&error, &destination) => continue,
                Err(_) => return Err(FileError::SaveFailed),
            }
        }
        let (name, destination) = published.ok_or(FileError::SaveFailed)?;
        // Windows and Android moved the owned path; Linux retained its link.
        #[cfg(any(windows, target_os = "android"))]
        {
            self.temporary = None;
        }
        if self
            .remove_partial()
            .and_then(|()| crate::native_files::sync_directory(&self.directory))
            .is_err()
        {
            let _ = std::fs::remove_file(&destination);
            return Err(FileError::SaveFailed);
        }
        self.saved = Some(destination);
        Ok(name)
    }
}

#[cfg(windows)]
const NATIVE_NAME_UNITS: NameUnits = NameUnits::Utf16;
#[cfg(not(windows))]
const NATIVE_NAME_UNITS: NameUnits = NameUnits::Bytes;

fn native_basename(name: &str) -> bool {
    #[cfg(windows)]
    {
        // Win32 also reserves the device portion of names that have extensions.
        let device = name
            .split('.')
            .next()
            .unwrap_or(name)
            .trim_end_matches(' ')
            .to_ascii_uppercase();
        if name.ends_with(['.', ' '])
            || name.contains(['<', '>', '"', '|', '?', '*'])
            || matches!(
                device.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
            || device
                .strip_prefix("COM")
                .or_else(|| device.strip_prefix("LPT"))
                .is_some_and(|port| {
                    matches!(
                        port,
                        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    )
                })
        {
            return false;
        }
    }
    file_transfer::is_basename(name)
}

#[cfg(unix)]
fn native_name_limit(file: &File) -> io::Result<usize> {
    Ok((rustix::fs::fstatvfs(file)?.f_namemax as usize).min(file_transfer::MAX_BASENAME))
}

#[cfg(windows)]
fn native_name_limit(file: &File) -> io::Result<usize> {
    use std::{os::windows::io::AsRawHandle, ptr::null_mut};
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;
    let mut limit = 0;
    // The file handle is live, and only the component limit is requested.
    let result = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &mut limit,
            null_mut(),
            null_mut(),
            0,
        )
    };
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((limit as usize).min(file_transfer::MAX_BASENAME))
}

fn name_occupied(error: &io::Error, path: &Path) -> bool {
    #[cfg(windows)]
    if error.kind() == io::ErrorKind::PermissionDenied {
        // MoveFileExW can report AccessDenied when the target is a directory.
        return std::fs::symlink_metadata(path)
            .is_ok_and(|metadata| metadata.is_dir() || metadata.file_type().is_symlink());
    }
    #[cfg(not(windows))]
    let _ = path;
    error.kind() == io::ErrorKind::AlreadyExists
}

impl FileSink for NativeSink {
    fn write(&mut self, offset: u64, bytes: Vec<u8>) -> FileFuture<'_, ()> {
        Box::pin(async move {
            let file = self.file.as_mut().ok_or(FileError::SaveFailed)?;
            file.seek(io::SeekFrom::Start(offset))
                .await
                .map_err(|_| FileError::SaveFailed)?;
            file.write_all(&bytes)
                .await
                .map_err(|_| FileError::SaveFailed)
        })
    }
    fn save(&mut self) -> FileFuture<'_, String> {
        Box::pin(async move {
            // Keep the handle owned by the sink through every cancellable I/O
            // await, so abort can join it before deleting a Windows partial.
            let file = self.file.as_mut().ok_or(FileError::SaveFailed)?;
            file.flush().await.map_err(|_| FileError::SaveFailed)?;
            file.sync_all().await.map_err(|_| FileError::SaveFailed)?;
            drop(self.file.take());
            self.publish()
        })
    }
    fn local_path(&self) -> Option<&Path> {
        self.saved.as_deref()
    }
    fn discard(&mut self) -> FileFuture<'_, ()> {
        Box::pin(self.abort())
    }
}
impl Drop for NativeSink {
    fn drop(&mut self) {
        self.file.take();
        let _ = self.remove_partial();
    }
}

enum ReceiveSink {
    File(NativeSink),
    Directory(TreeSink),
}
impl ReceiveSink {
    fn sink(&mut self) -> &mut (dyn FileSink + Send) {
        match self {
            Self::File(s) => s,
            Self::Directory(s) => s,
        }
    }
}
impl FileSink for ReceiveSink {
    fn begin_entry(&mut self, entry: &file_transfer::TreeEntry) -> Result<(), FileError> {
        self.sink().begin_entry(entry)
    }
    fn finish_entry(&mut self) -> FileFuture<'_, ()> {
        self.sink().finish_entry()
    }
    fn write(&mut self, offset: u64, bytes: Vec<u8>) -> FileFuture<'_, ()> {
        self.sink().write(offset, bytes)
    }
    fn save(&mut self) -> FileFuture<'_, String> {
        self.sink().save()
    }
    fn discard(&mut self) -> FileFuture<'_, ()> {
        self.sink().discard()
    }
    fn local_path(&self) -> Option<&Path> {
        match self {
            Self::File(s) => s.local_path(),
            Self::Directory(s) => s.local_path(),
        }
    }
}

type Partial = Arc<tokio::sync::Mutex<PartialFile<ReceiveSink>>>;

#[derive(Clone)]
pub(crate) enum ReceiveDirectory {
    Fixed(PathBuf),
    #[cfg(windows)]
    Downloads,
}

impl ReceiveDirectory {
    fn resolve(&self) -> Result<PathBuf, FileError> {
        match self {
            Self::Fixed(path) => Ok(path.clone()),
            #[cfg(windows)]
            Self::Downloads => crate::native_files::system_downloads_directory()
                .and_then(std::fs::canonicalize)
                .map_err(|_| FileError::SaveFailed),
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct DragFile {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub tree_entries: Option<u64>,
}

impl DragFile {
    pub fn valid(&self) -> bool {
        self.id.len() == 32
            && self.id.bytes().all(|b| b.is_ascii_hexdigit())
            && file_transfer::is_basename(&self.name)
            && self.name.encode_utf16().count() <= file_transfer::MAX_BASENAME
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct DragSelection {
    pub items: Vec<DragFile>,
}

impl DragSelection {
    // The first task ID also identifies this one-shot release on the input stream.
    pub fn id(&self) -> &str {
        &self.items[0].id
    }

    pub fn valid(&self) -> bool {
        let mut ids = BTreeSet::new();
        !self.items.is_empty()
            && self
                .items
                .iter()
                .all(|item| item.valid() && ids.insert(&item.id))
    }
}

struct SelectedDestination {
    peer: String,
    selection: DragSelection,
    directory: PathBuf,
    cancel: tokio_util::sync::CancellationToken,
}

/// Retained by the interactive receiver until the source reports its transfer
/// result, or the control operation is cancelled. Once prepared, the partial
/// owns the directory across reconnects on the Files service.
pub(crate) struct DestinationBinding {
    files: Arc<NativeFiles>,
    target: Arc<SelectedDestination>,
}

impl DestinationBinding {
    pub async fn cancelled(&self) {
        self.target.cancel.cancelled().await;
    }
}

impl Drop for DestinationBinding {
    fn drop(&mut self) {
        let mut targets = self.files.destinations.lock().unwrap();
        if targets
            .get(self.target.selection.id())
            .is_some_and(|target| Arc::ptr_eq(target, &self.target))
        {
            targets.remove(self.target.selection.id());
        }
    }
}

impl<S: FileSource + Send> FileUpload for Outgoing<S> {
    fn transfer<'a>(
        &'a mut self,
        mut stream: DataStream,
        offer: &'a FileOffer,
        progress: &'a mut SendProgress<'_>,
    ) -> FileFuture<'a, FileReceipt, SendError> {
        Box::pin(async move {
            let update = |event| progress.update(event);
            match self {
                Outgoing::File(file) => {
                    file_transfer::transfer_file(&mut stream, offer, file, update).await
                }
                Outgoing::Directory(tree) => tree.send(stream, offer, update).await,
            }
        })
    }
}

pub(crate) struct NativeFiles {
    gate: crate::admission_gate::AdmissionGate,
    access: Mutex<Option<crate::service_policy::ServiceAccess>>,
    directory: Mutex<Option<ReceiveDirectory>>,
    destinations: Mutex<BTreeMap<String, Arc<SelectedDestination>>>,
    partials: tokio::sync::Mutex<BTreeMap<String, Partial>>,
    pub tasks: FileTasks,
    shares: share::FileShares,
    jobs: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    generation: AtomicU64,
    dials: PeerDials,
    receivers: Mutex<BTreeMap<(usize, Option<u64>), ServiceTransport>>,
    stopped: AtomicBool,
}

pub(crate) struct FileOwner(pub Arc<NativeFiles>);
impl Drop for FileOwner {
    fn drop(&mut self) {
        self.0.stopped.store(true, Ordering::Release);
        self.0.deactivate();
        self.0.tasks.stop_all(false, FileError::ServiceDisabled);
        self.0.close_receivers();
    }
}

struct ReceiveOwner {
    service: Arc<NativeFiles>,
    connection: (usize, Option<u64>),
}

impl Drop for ReceiveOwner {
    fn drop(&mut self) {
        self.service
            .receivers
            .lock()
            .unwrap()
            .remove(&self.connection);
    }
}

impl NativeFiles {
    pub fn new(gate: crate::admission_gate::AdmissionGate) -> Self {
        Self {
            gate,
            access: Mutex::new(None),
            directory: Mutex::new(None),
            destinations: Default::default(),
            partials: Default::default(),
            tasks: Default::default(),
            shares: Default::default(),
            jobs: Default::default(),
            generation: Default::default(),
            dials: Default::default(),
            receivers: Default::default(),
            stopped: Default::default(),
        }
    }
    pub fn update_access(self: &Arc<Self>, access: crate::service_policy::ServiceAccess) {
        *self.access.lock().unwrap() = Some(access);
        self.enforce_access();
    }
    fn member_pair(&self, peer: &str) -> bool {
        peer.parse().ok().is_some_and(|peer| {
            self.access
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|access| access.member(access.local) && access.member(peer))
        })
    }
    fn permits(&self, peer: &str, receive: bool) -> bool {
        peer.parse().ok().is_some_and(|peer| {
            self.access.lock().unwrap().as_ref().is_some_and(|access| {
                if receive {
                    access.can_receive(peer)
                } else {
                    access.can_send(peer)
                }
            })
        })
    }
    pub(crate) fn enforce_access(self: &Arc<Self>) {
        let access = self.access.lock().unwrap().clone();
        let Some(access) = access else { return };
        let mut peers: Vec<_> = access.auth.nodes().into_iter().map(|(id, _)| id).collect();
        peers.extend(
            access
                .ledger
                .guests()
                .into_iter()
                .filter_map(|guest| guest.guest),
        );
        let denied = peers
            .into_iter()
            .filter(|peer| !access.can_receive(*peer))
            .map(|id| *id.as_bytes())
            .collect();
        self.gate.update_file_policy(access.guest_pairs(), denied);
        for connection in self.receivers.lock().unwrap().values() {
            if !self.permits(&connection.remote_id().to_string(), true) {
                connection.abort(file_transfer::stop_code(FileError::AccessRevoked), b"file access revoked");
            }
        }
        for task in self.tasks.status() {
            if !task.state.terminal() && !self.permits(&task.peer, task.direction == "receive") {
                let _ = self.stop_task(&task.id, FileError::AccessRevoked);
            }
        }
    }
    pub async fn enable(&self, setting: ReceiveDirectory) -> Result<(), FileError> {
        let generation = self.generation.load(Ordering::Acquire);
        if self.directory.lock().unwrap().is_some() {
            return Err(FileError::Busy);
        }
        let directory = setting.resolve()?;
        tokio::fs::create_dir_all(&directory)
            .await
            .map_err(|_| FileError::SaveFailed)?;
        let directory = tokio::fs::canonicalize(&directory)
            .await
            .map_err(|_| FileError::SaveFailed)?;
        if !directory.is_dir() {
            return Err(FileError::SaveFailed);
        }
        let mut active = self.directory.lock().unwrap();
        if active.is_some() || generation != self.generation.load(Ordering::Acquire) {
            return Err(FileError::Busy);
        }
        *active = Some(match setting {
            ReceiveDirectory::Fixed(_) => ReceiveDirectory::Fixed(directory),
            #[cfg(windows)]
            ReceiveDirectory::Downloads => ReceiveDirectory::Downloads,
        });
        self.generation.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    pub fn receive_directory(&self) -> Result<Option<PathBuf>, FileError> {
        let setting = self.directory.lock().unwrap().clone();
        setting.map(|directory| directory.resolve()).transpose()
    }

    pub fn set_receive_directory(&self, directory: PathBuf) {
        if let Some(active) = self.directory.lock().unwrap().as_mut() {
            *active = ReceiveDirectory::Fixed(directory);
        }
    }

    fn deactivate(&self) {
        let mut directory = self.directory.lock().unwrap();
        directory.take();
        for target in std::mem::take(&mut *self.destinations.lock().unwrap()).into_values() {
            target.cancel.cancel();
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    fn close_receivers(&self) {
        // This also wakes network setup before a task/partial exists. Its
        // storage future remains owned and is joined; closing the transport
        // never aborts an in-flight filesystem operation.
        for connection in self.receivers.lock().unwrap().values() {
            connection.abort(file_transfer::stop_code(FileError::ServiceDisabled), b"file service disabled");
        }
    }

    pub async fn disable(&self) {
        self.deactivate();
        self.tasks.stop_all(true, FileError::ServiceDisabled);
        self.close_receivers();
        let partials: Vec<_> = self
            .partials
            .lock()
            .await
            .iter()
            .map(|(id, partial)| (id.clone(), partial.clone()))
            .collect();
        for (id, partial) in partials {
            // Join any current write before returning the disabled state.
            // Dropping the last sink removes only this service's partial file.
            file_transfer::discard_partial(
                &mut *partial.lock().await,
                &self.tasks,
                self.tasks.stop_reason(&id),
            )
            .await;
            self.partials.lock().await.remove(&id);
        }
    }

    pub fn enabled(&self) -> bool {
        self.directory.lock().unwrap().is_some()
            && self.access.lock().unwrap().as_ref().is_some_and(|access| {
                !access.member(access.local)
                    || access
                        .ledger
                        .declaration(access.local, crate::service_policy::Service::Files)
                        .is_some_and(|declaration| declaration.capable && declaration.enabled)
            })
    }

    pub(crate) fn track_job(&self, job: tokio::task::JoinHandle<()>) {
        let mut jobs = self.jobs.lock().unwrap();
        jobs.retain(|job| !job.is_finished());
        jobs.push(job);
    }

    pub fn cancel(self: &Arc<Self>, id: &str) -> Result<bool, FileError> {
        self.stop_task(id, FileError::Cancelled)
    }

    fn stop_task(self: &Arc<Self>, id: &str, reason: FileError) -> Result<bool, FileError> {
        let requested = self.tasks.stop(id, reason)?;
        if requested
            && self
                .tasks
                .status_for(id)
                .is_some_and(|status| status.direction == "receive")
        {
            let service = self.clone();
            let id = id.to_owned();
            self.track_job(tokio::spawn(async move {
                let partial = service.partials.lock().await.get(&id).cloned();
                if let Some(partial) = partial {
                    file_transfer::discard_partial(
                        &mut *partial.lock().await,
                        &service.tasks,
                        reason,
                    )
                    .await;
                    service.partials.lock().await.remove(&id);
                }
            }));
        }
        Ok(requested)
    }

    pub(crate) async fn expire_partials(&self) {
        let expired: Vec<_> = self
            .partials
            .lock()
            .await
            .keys()
            .filter(|id| self.tasks.expired(id))
            .cloned()
            .collect();
        for id in expired {
            let partial = self.partials.lock().await.get(&id).cloned();
            if let Some(partial) = partial {
                let mut partial = partial.lock().await;
                if self.tasks.expired(&id) {
                    file_transfer::discard_partial(
                        &mut *partial,
                        &self.tasks,
                        FileError::Interrupted,
                    )
                    .await;
                    self.partials.lock().await.remove(&id);
                }
            }
        }
    }

    pub(crate) fn accepts_desktop_drop(&self, peer: &str) -> bool {
        self.enabled() && self.permits(peer, true) && self.member_pair(peer)
    }

    pub(crate) fn bind_destination(
        self: &Arc<Self>,
        peer: &str,
        selection: &DragSelection,
        directory: PathBuf,
    ) -> Result<DestinationBinding, FileError> {
        let directory_setting = self.directory.lock().unwrap();
        if directory_setting.is_none() || !self.permits(peer, true) || !self.member_pair(peer) {
            return Err(FileError::Rejected);
        }
        if !selection.valid() || !directory.is_absolute() || !directory.is_dir() {
            return Err(FileError::InvalidFile);
        }
        let mut destinations = self.destinations.lock().unwrap();
        let ids: BTreeSet<_> = selection.items.iter().map(|item| &item.id).collect();
        if destinations.len() >= ACTIVE_TASKS
            || destinations.values().any(|binding| {
                binding
                    .selection
                    .items
                    .iter()
                    .any(|item| ids.contains(&item.id))
            })
        {
            return Err(FileError::Busy);
        }
        let target = Arc::new(SelectedDestination {
            peer: peer.to_owned(),
            selection: selection.clone(),
            directory,
            cancel: Default::default(),
        });
        destinations.insert(selection.id().to_owned(), target.clone());
        Ok(DestinationBinding {
            files: self.clone(),
            target,
        })
    }

    pub fn start_file(
        self: &Arc<Self>,
        resources: Arc<ResourceEndpoint>,
        address: EndpointAddr,
        name: String,
        size: u64,
        source: impl FileSource + Send + 'static,
    ) -> Result<String, FileError> {
        let task = Self::send_task(&address.id.to_string(), name, size);
        let id = task.id.clone();
        let cancel = self.begin_send(&task)?;
        let service = self.clone();
        let job = tokio::spawn(async move {
            let result = service
                .send_registered(
                    resources,
                    address,
                    &task,
                    Outgoing::File(source),
                    cancel,
                    false,
                )
                .await;
            service.tasks.finish(&task.id, &result);
        });
        self.track_job(job);
        Ok(id)
    }

    fn send_task(peer: &str, name: String, size: u64) -> FileTaskStatus {
        FileTaskStatus::new(Self::new_task_id(), "send", peer.into(), name, size)
    }

    fn new_task_id() -> String {
        hex::encode(rand::random::<[u8; 16]>())
    }

    fn check_send(&self, peer: &str) -> Result<(), FileError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(FileError::ServiceDisabled);
        }
        if !self.permits(peer, false) {
            return Err(FileError::Rejected);
        }
        Ok(())
    }

    fn begin_send(
        &self,
        task: &FileTaskStatus,
    ) -> Result<tokio_util::sync::CancellationToken, FileError> {
        self.check_send(&task.peer)?;
        let cancel = self.tasks.begin(task.clone())?;
        if self.stopped.load(Ordering::Acquire) {
            self.tasks.stop(&task.id, FileError::ServiceDisabled)?;
        }
        Ok(cancel)
    }

    async fn send_registered(
        self: &Arc<Self>,
        resources: Arc<ResourceEndpoint>,
        address: EndpointAddr,
        task: &FileTaskStatus,
        source: Outgoing<impl FileSource + Send>,
        cancel: tokio_util::sync::CancellationToken,
        selected_destination: bool,
    ) -> Result<FileReceipt, FileError> {
        let work = self.send_inner(resources, address, source, task, selected_destination);
        tokio::select! { biased;
            _ = cancel.cancelled() => Err(self.tasks.stop_reason(&task.id)),
            result = work => result,
        }
    }

    async fn send_inner(
        self: &Arc<Self>,
        resources: Arc<ResourceEndpoint>,
        address: EndpointAddr,
        mut source: Outgoing<impl FileSource + Send>,
        task: &FileTaskStatus,
        selected_destination: bool,
    ) -> Result<FileReceipt, FileError> {
        let id = task.id.clone();
        let size = task.size;
        let (tree_entries, sha256) = match &mut source {
            Outgoing::File(file) => (None, source_digest(file, size).await?),
            Outgoing::Directory(tree) => {
                let permitted = self.member_pair(&address.id.to_string());
                if !permitted {
                    return Err(FileError::Rejected);
                }
                tree.prepare().await?;
                (Some(tree.count()), String::new())
            }
        };
        let offer = FileOffer {
            selected_destination,
            tree_entries,
            id: id.clone(),
            name: task.name.clone(),
            size,
            sha256,
        };
        file_transfer::run_send(
            &self.tasks,
            &offer,
            crate::connection_budget::DEFAULT,
            |_deadline| {
                let service = self.clone();
                let resources = resources.clone();
                let address = address.clone();
                async move {
                    let connection = service
                        .dials
                        .connect(&resources, address, MemberService::Files)
                        .await
                        .map_err(|error| {
                            if error.downcast_ref::<io::Error>().is_some_and(|cause| {
                                cause.kind() == io::ErrorKind::PermissionDenied
                            }) {
                                FileError::Rejected
                            } else {
                                FileError::Interrupted
                            }
                        })?;
                    let owner = SendStream::new(connection, |connection| {
                        connection.end(b"file send ended")
                    });
                    let stream = owner.connection.stream(true).await.map_err(|error| {
                        owner
                            .connection
                            .peer_error()
                            .unwrap_or_else(|| file_transfer::wire(error))
                    })?;
                    Ok((owner, stream))
                }
            },
            &mut source,
        )
        .await
    }

    async fn prepare(
        self: &Arc<Self>,
        offer: &FileOffer,
        peer: &str,
        cancel: &tokio_util::sync::CancellationToken,
        retained_only: bool,
    ) -> Result<Partial, FileError> {
        offer.validate()?;
        if !self.enabled() {
            return Err(FileError::ServiceDisabled);
        }
        if !self.permits(peer, true) {
            return Err(FileError::Rejected);
        }
        let generation = self.generation.load(Ordering::Acquire);
        self.enforce_access();
        self.expire_partials().await;
        let mut partials = self.partials.lock().await;
        if generation != self.generation.load(Ordering::Acquire) {
            return Err(FileError::ServiceDisabled);
        }
        if let Some(partial) = partials.get(&offer.id) {
            let partial = partial.clone();
            drop(partials);
            let matches = {
                let file = partial.lock().await;
                file.offer == *offer && file.peer == peer
            };
            return if matches {
                Ok(partial)
            } else {
                Err(FileError::Rejected)
            };
        }
        if retained_only {
            return Err(FileError::UnknownTask);
        }
        // Completed sinks are closed. Their cache bound is independent of
        // summary eviction/reuse by unrelated send or rejected receive tasks.
        if partials.len() >= file_transfer::TASK_HISTORY {
            let completed = partials.iter().find_map(|(id, partial)| {
                partial
                    .try_lock()
                    .ok()
                    .filter(|file| file.receipt.is_some())
                    .map(|_| id.clone())
            });
            if let Some(id) = completed {
                partials.remove(&id);
            } else {
                return Err(FileError::Busy);
            }
        }
        if partials
            .values()
            .filter(|partial| {
                partial
                    .try_lock()
                    .map_or(true, |file| file.receipt.is_none())
            })
            .count()
            >= ACTIVE_TASKS
        {
            return Err(FileError::Busy);
        }
        let dir = if offer.selected_destination {
            let destinations = self.destinations.lock().unwrap();
            let binding = destinations
                .values()
                .find(|target| {
                    target.peer == peer
                        && target.selection.items.iter().any(|item| {
                            item.id == offer.id
                                && item.name == offer.name
                                && item.size == offer.size
                                && item.tree_entries == offer.tree_entries
                        })
                })
                .ok_or(FileError::Rejected)?;
            binding.directory.clone()
        } else {
            self.directory
                .lock()
                .unwrap()
                .clone()
                .ok_or(FileError::ServiceDisabled)?
                .resolve()?
        };
        let mut sink = if offer.tree_entries.is_some() {
            ReceiveSink::Directory(TreeSink::new(&dir, &offer.name)?)
        } else {
            ReceiveSink::File(NativeSink::new(&dir, offer).await?)
        };
        if cancel.is_cancelled() || generation != self.generation.load(Ordering::Acquire) {
            let reason = if cancel.is_cancelled() {
                self.tasks.stop_reason(&offer.id)
            } else {
                FileError::ServiceDisabled
            };
            let reason =
                file_transfer::reject_prepared(&mut sink, &self.tasks, &offer.id, reason).await;
            return Err(reason);
        }
        let partial = Arc::new(tokio::sync::Mutex::new(PartialFile::new(
            offer.clone(),
            peer.into(),
            sink,
        )));
        partials.insert(offer.id.clone(), partial.clone());
        Ok(partial)
    }

    async fn reject_receive(&self, offer: &FileOffer, peer: &str, reason: FileError) {
        let partial = self.partials.lock().await.get(&offer.id).cloned();
        if let Some(partial) = partial {
            let remove = file_transfer::reject_owned_partial(
                &mut *partial.lock().await,
                &self.tasks,
                offer,
                peer,
                reason,
            )
            .await;
            if remove {
                self.partials.lock().await.remove(&offer.id);
            }
        } else {
            self.tasks.fail_receive(&offer.id, reason);
        }
    }

    /// Once file I/O can start, the service owns the entire future. The
    /// listener may abort its finite handshakes, but never an in-flight
    /// filesystem open/write/save whose completion must be joined at close.
    pub fn receive(self: &Arc<Self>, connection: ServiceTransport) {
        {
            let mut receivers = self.receivers.lock().unwrap();
            if self.stopped.load(Ordering::Acquire) {
                connection.abort(file_transfer::stop_code(FileError::ServiceDisabled), b"file host closed");
                return;
            }
            if receivers.len() >= 16 {
                connection.abort(file_transfer::stop_code(FileError::Busy), b"file receiver busy");
                return;
            }
            receivers.insert(connection.flow_id(), connection.clone());
        }
        let owner = ReceiveOwner {
            service: self.clone(),
            connection: connection.flow_id(),
        };
        self.track_job(tokio::spawn(async move {
            let owner = owner;
            owner.service.receive_inner(connection).await;
        }));
    }

    async fn receive_inner(self: &Arc<Self>, connection: ServiceTransport) {
        let mut stream = match connection.stream(false).await {
            Ok(stream) => stream,
            Err(_) => return,
        };
        let request = match stream.read_control::<FileRequest>().await {
            Ok(request) => request,
            Err(_) => return,
        };
        let peer = connection.remote_id().to_string();
        let enabled = self.enabled();
        let permitted = enabled && self.permits(&peer, true);
        let Some(request) = request
            .transfer_or_answer(&mut stream, &self.tasks, &peer, permitted)
            .await
        else {
            wait_for_sender(&connection).await;
            return;
        };
        let offer = &request.offer;
        if !permitted {
            let reason = if enabled {
                FileError::Rejected
            } else {
                FileError::ServiceDisabled
            };
            let _ = stream.write_control(&Reply::Failed { reason }).await;
            let _ = stream.finish();
            wait_for_sender(&connection).await;
            return;
        }
        let needs_approval = self.enabled()
            && peer.parse().ok().is_some_and(|peer| {
                self.access
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|access| !access.member(peer) && access.can_receive(peer))
            });
        if offer.tree_entries.is_some() && !self.member_pair(&peer) {
            let _ = stream
                .write_control(&Reply::Failed {
                    reason: FileError::Rejected,
                })
                .await;
            let _ = stream.finish();
            wait_for_sender(&connection).await;
            return;
        }
        let mut reservation = match request.reserve(&self.tasks, &peer, needs_approval) {
            Ok(reservation) => reservation,
            Err(reason) => {
                let _ = stream.write_control(&Reply::Failed { reason }).await;
                let _ = stream.finish();
                wait_for_sender(&connection).await;
                return;
            }
        };
        if let Err(reason) = reservation.await_approval(&connection).await {
            self.reject_receive(offer, &peer, reason).await;
            let _ = stream.write_control(&Reply::Failed { reason }).await;
            let _ = stream.finish();
            wait_for_sender(&connection).await;
            return;
        }
        if let Some(receipt) = reservation.completed_receipt() {
            let _ = stream.write_control(&Reply::Saved { receipt }).await;
            let _ = stream.finish();
            wait_for_sender(&connection).await;
            return;
        }
        reservation.preparing();
        let partial = match self
            .prepare(offer, &peer, &reservation.token(), request.retained_only())
            .await
        {
            Ok(partial) => partial,
            Err(reason) => {
                self.reject_receive(offer, &peer, reason).await;
                let _ = stream.write_control(&Reply::Failed { reason }).await;
                let _ = stream.finish();
                wait_for_sender(&connection).await;
                return;
            }
        };
        let mut partial = partial.lock().await;
        if partial.offer != *offer || partial.peer != connection.remote_id().to_string() {
            let remove = file_transfer::reject_owned_partial(
                &mut partial,
                &self.tasks,
                offer,
                &peer,
                FileError::Rejected,
            )
            .await;
            drop(partial);
            if remove {
                self.partials.lock().await.remove(&offer.id);
            }
            let _ = stream
                .write_control(&Reply::Failed {
                    reason: FileError::Rejected,
                })
                .await;
            let _ = stream.finish();
            wait_for_sender(&connection).await;
            return;
        }
        let id = offer.id.clone();
        let result =
            file_transfer::run_receive(&mut stream, &mut partial, &self.tasks, &connection).await;
        if result.is_err() && result != Err(FileError::Interrupted) {
            self.partials.lock().await.remove(&id);
        }
        drop(partial);
        wait_for_sender(&connection).await;
    }

    pub async fn close(&self) {
        self.stopped.store(true, Ordering::Release);
        self.tasks.stop_all(false, FileError::ServiceDisabled);
        // Invalidate preparation before joining it. A pending create/open
        // must complete under its owner and clean up, rather than becoming a
        // fresh uncancelled receive after the close request.
        self.disable().await;
        let jobs = std::mem::take(&mut *self.jobs.lock().unwrap());
        for job in jobs {
            let _ = job.await;
        }
    }
}

async fn wait_for_sender(connection: &ServiceTransport) {
    let _ = tokio::time::timeout(Duration::from_secs(5), connection.wait_for_drain()).await;
    connection.end(b"file receive ended");
}

async fn source_digest(source: &mut impl FileSource, size: u64) -> Result<String, FileError> {
    let mut hash = Sha256::new();
    let mut offset = 0;
    loop {
        let length = (size - offset).min(CHUNK_BYTES as u64) as usize;
        let bytes = source.read_at(offset, length).await?;
        if bytes.len() != length {
            return Err(FileError::SourceFailed);
        }
        hash.update(&bytes);
        offset += length as u64;
        if offset == size {
            break;
        }
    }
    Ok(hex::encode(hash.finalize()))
}

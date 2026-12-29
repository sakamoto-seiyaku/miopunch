use std::sync::Mutex as SyncMutex;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::FutureExt as _;
use miocube_types::files::FileReceipt;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt as _;
use zeroize::Zeroizing;

use crate::{
    file_transfer::{self, FileError, FileFuture, FileSource, FileState},
    local_frame::{BinaryChannelKind, BinaryFrame, BinaryPayload},
    spool_file::{SpoolBudget, SpoolFile, SpoolLimit, SpoolReservation, UploadSpool},
    terminal::{self, TerminalInput, TerminalOutput, TerminalRequest},
};

use super::*;

/// Admin node archives have their own handshake and state machine. They never
/// enter the file task, receipt, spool or Operator stream machinery.
pub mod archive {
    use super::*;
    use crate::node_backup::MAX_NODE_BACKUP_FILE_LEN;

    const CHUNK: usize = 64 * 1024;
    const CHANNEL: BinaryChannelKind = BinaryChannelKind::LocalApiStream;

    pub(crate) fn valid_length(length: u64) -> bool {
        (1..=MAX_NODE_BACKUP_FILE_LEN as u64).contains(&length)
    }

    /// The empty final frame commits the declared body. Neither EOF nor the
    /// last data chunk authorizes the receiver to import or publish it.
    pub(crate) fn chunks(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
        bytes.chunks(CHUNK).chain(std::iter::once(&[][..]))
    }

    pub(crate) async fn write_chunk(
        writer: &mut (impl AsyncWrite + Unpin),
        chunk: &[u8],
    ) -> Result<(), IpcError> {
        local_frame::write_binary_frame_with_timeout(writer, CHANNEL, chunk, WRITE_TIMEOUT).await
    }

    /// Only the second response can acknowledge an import. An error in either
    /// phase is a normal rejection; malformed framing invalidates the connection.
    pub async fn upload(
        stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
        bytes: &[u8],
        passphrase: RecoveryPassphrase,
    ) -> Result<Response, IpcError> {
        let length = bytes.len() as u64;
        if !valid_length(length) {
            return Err(protocol("invalid node archive length"));
        }
        let request = Request::OpenArchive {
            operation: ArchiveOperation::Import { length },
            passphrase,
        };
        match connect_and_call(stream, request).await? {
            Response::ArchiveReady { length: accepted } if accepted == length => {}
            rejection @ Response::Error { .. } => return Ok(rejection),
            _ => return Err(protocol("invalid node archive header")),
        }
        send(stream, bytes).await?;
        match read_response(stream).await? {
            result @ (Response::Ok | Response::Error { .. }) => Ok(result),
            _ => Err(protocol("expected a node import receipt")),
        }
    }

    pub(in crate::local_api) async fn send(
        writer: &mut (impl AsyncWrite + Unpin),
        bytes: &[u8],
    ) -> Result<(), IpcError> {
        for chunk in chunks(bytes) {
            write_chunk(writer, chunk).await?;
        }
        Ok(())
    }

    pub(crate) struct Receiver {
        length: usize,
        bytes: Zeroizing<Vec<u8>>,
    }

    impl Receiver {
        pub(crate) fn new(length: u64) -> Result<Self, IpcError> {
            if !valid_length(length) {
                return Err(protocol("invalid node archive length"));
            }
            Ok(Self {
                length: length as usize,
                bytes: Zeroizing::new(Vec::with_capacity(length as usize)),
            })
        }

        pub(crate) fn push(&mut self, frame: &[u8]) -> Result<Option<LocalApiSecret>, IpcError> {
            let expected = CHUNK.min(self.length - self.bytes.len());
            if frame.first() != Some(&(CHANNEL as u8)) || frame.len() != expected + 1 {
                return Err(protocol("invalid node archive chunk"));
            }
            if expected != 0 {
                self.bytes.extend_from_slice(&frame[1..]);
                return Ok(None);
            }
            String::from_utf8(std::mem::take(&mut *self.bytes))
                .map(|text| Some(text.into()))
                .map_err(|error| {
                    drop(Zeroizing::new(error.into_bytes()));
                    protocol("invalid node archive encoding")
                })
        }
    }

    pub async fn receive(
        stream: &mut (impl AsyncRead + Unpin),
        length: u64,
    ) -> Result<LocalApiSecret, IpcError> {
        let mut archive = Receiver::new(length)?;
        let mut reader = FrameReader::new();
        loop {
            let (kind, frame) = tokio::time::timeout(
                WRITE_TIMEOUT,
                reader.read_zeroizing_frame_with_limit(stream, CHUNK + 1),
            )
            .await
            .map_err(|_| IpcError::Timeout("node archive read"))??;
            if kind != FrameKind::BinaryPayload {
                return Err(protocol("expected a node archive chunk"));
            }
            if let Some(envelope) = archive.push(&frame)? {
                return Ok(envelope);
            }
        }
    }
}

const FILE_CHUNK: usize = 64 * 1024;
const BATCH_FRAMES: usize = 16;
type InputData = BinaryPayload<Zeroizing<Vec<u8>>>;
type ReadBatch = VecDeque<Zeroizing<Vec<u8>>>;

const HOST_FILE_PREFIX: &str = ".localapi-file-";
static DISK_WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

async fn disk_permit() -> tokio::sync::SemaphorePermit<'static> {
    DISK_WORKERS
        .acquire()
        .await
        .expect("static disk worker pool")
}

async fn disk_job<T: Send + 'static>(
    job: impl FnOnce() -> ApiResult<T> + Send + 'static,
) -> ApiResult<T> {
    let permit = disk_permit().await;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        job()
    })
    .await
    .map_err(|_| error(Code::Internal, "file staging worker stopped"))?
}

pub(super) struct NativeStream {
    client: Arc<NativeClient>,
    id: Option<String>,
    kind: NativeKind,
}

#[derive(Clone, Copy)]
enum NativeKind {
    Terminal,
    Forward,
}

impl NativeStream {
    fn new(client: Arc<NativeClient>, id: String, kind: NativeKind) -> Self {
        Self {
            client,
            id: Some(id),
            kind,
        }
    }

    fn id(&self) -> &str {
        self.id.as_deref().expect("open native stream")
    }

    pub(super) fn forward(client: Arc<NativeClient>, id: String) -> Self {
        Self::new(client, id, NativeKind::Forward)
    }

    pub(super) fn disarm(&mut self) {
        self.id = None;
    }

    pub(super) async fn stop(&mut self, graceful: bool) {
        let Some(id) = self.id.clone() else { return };
        stop_native(&self.client, &id, &self.kind, graceful).await;
        self.id = None;
    }
}

impl Drop for NativeStream {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else { return };
        let client = self.client.clone();
        let kind = self.kind;
        tokio::spawn(async move {
            stop_native(&client, &id, &kind, false).await;
        });
    }
}

async fn stop_native(client: &NativeClient, id: &str, kind: &NativeKind, graceful: bool) {
    match kind {
        NativeKind::Terminal if graceful => {
            let _ = client.detach_terminal(id).await;
        }
        NativeKind::Terminal => {
            let _ = client.cancel_terminal(id).await;
        }
        NativeKind::Forward => {
            let _ = client.stop_forwarding(id).await;
        }
    }
}

#[derive(Clone)]
pub(super) struct Staged(Arc<SyncMutex<SpoolFile>>);

impl From<SpoolFile> for Staged {
    fn from(spool: SpoolFile) -> Self {
        Self(Arc::new(SyncMutex::new(spool)))
    }
}

fn staging_limit(limit: &SpoolLimit) -> Failure {
    match limit {
        SpoolLimit::PerFile => invalid("file exceeds the staging size limit"),
        SpoolLimit::Process => error(Code::Busy, "the process file staging budget is exhausted"),
    }
}

fn staging_io(err: io::Error) -> Failure {
    match err
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<SpoolLimit>())
    {
        Some(limit) => staging_limit(limit),
        None => error(
            Code::Internal,
            format!("file staging I/O failed: {}", err.kind()),
        ),
    }
}

impl Staged {
    #[cfg(test)]
    pub(super) async fn append(&self, bytes: Zeroizing<Vec<u8>>) -> ApiResult<()> {
        let spool = self.0.clone();
        let permit = disk_permit().await;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            spool.lock().unwrap().append(&bytes)
        })
        .await
        .map_err(|_| error(Code::Internal, "file staging worker stopped"))?
        .map_err(staging_io)
    }

    fn spawn_read(
        &self,
        permit: tokio::sync::SemaphorePermit<'static>,
        offset: u64,
        length: usize,
    ) -> tokio::task::JoinHandle<ApiResult<ReadBatch>> {
        let spool = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut spool = spool.lock().unwrap();
            let mut frames = VecDeque::with_capacity(length.div_ceil(FILE_CHUNK));
            for start in (0..length).step_by(FILE_CHUNK) {
                let mut bytes = Zeroizing::new(vec![0; FILE_CHUNK.min(length - start)]);
                spool
                    .read_exact_at(offset + start as u64, &mut bytes)
                    .map_err(staging_io)?;
                frames.push_back(bytes);
            }
            Ok(frames)
        })
    }
}

impl FileSource for Staged {
    fn read_at(&mut self, offset: u64, length: usize) -> FileFuture<'_, Vec<u8>> {
        Box::pin(async move {
            let source = self.0.clone();
            disk_job(move || {
                let mut bytes = vec![0; length];
                source
                    .lock()
                    .unwrap()
                    .read_exact_at(offset, &mut bytes)
                    .map_err(staging_io)?;
                Ok(bytes)
            })
            .await
            .map_err(|_| FileError::SourceFailed)
        })
    }
}

pub(super) struct HostFile {
    directory: PathBuf,
    pub(super) path: PathBuf,
    _reservation: SpoolReservation,
}

impl HostFile {
    fn create(parent: &Path, reservation: SpoolReservation) -> ApiResult<Self> {
        let directory = parent.join(format!("{HOST_FILE_PREFIX}{:032x}", rand::random::<u128>()));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder
            .create(&directory)
            .map_err(|_| error(Code::Internal, "could not allocate host file staging"))?;
        Ok(Self {
            path: directory.join("file"),
            directory,
            _reservation: reservation,
        })
    }

    pub(super) fn for_receive(
        parent: &Path,
        size: u64,
        budget: &'static SpoolBudget,
    ) -> ApiResult<Self> {
        let reservation = budget
            .reserve_file(size)
            .map_err(|limit| staging_limit(&limit))?;
        let file = Self::create(parent, reservation)?;
        // The companion hook opens an existing destination for writing.
        // Publish an empty private spool and release its exclusive handle.
        SpoolFile::create_in(&file.directory)
            .and_then(|spool| spool.commit(&file.path))
            .map_err(|_| {
                error(
                    Code::Internal,
                    "could not create the host receive destination",
                )
            })?;
        Ok(file)
    }
}

impl Drop for HostFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_dir(&self.directory);
    }
}

#[cfg(any(windows, test))]
pub(crate) fn sweep_file_staging(root: &Path) -> io::Result<()> {
    use std::{fs, time::Duration};

    // At service startup there are no live writers. Ignore clock skew and
    // remove even newly created orphans from the previous process.
    crate::spool_file::cleanup_stale_spools(root, Duration::ZERO)?;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix(HOST_FILE_PREFIX))
            .is_some_and(|id| file_transfer::is_lowercase_hex(id, 32))
        {
            continue;
        }
        let directory = entry.path();
        if !is_plain_staging_object(&fs::symlink_metadata(&directory)?, true) {
            continue;
        }
        // A crash can leave "file", an empty directory, or an unpublished
        // spool. Do not remove anything else merely because its parent name
        // resembles one of our staging directories.
        let mut files = Vec::new();
        let mut recognized = true;
        for child in fs::read_dir(&directory)? {
            let child = child?;
            let name = child.file_name();
            let path = child.path();
            if (name != "file" && !crate::spool_file::is_spool_name(&name))
                || !is_plain_staging_object(&fs::symlink_metadata(&path)?, false)
            {
                recognized = false;
                break;
            }
            files.push(path);
        }
        if recognized {
            for path in files {
                fs::remove_file(path)?;
            }
            fs::remove_dir(directory)?;
        }
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn is_plain_staging_object(metadata: &std::fs::Metadata, directory: bool) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    if directory {
        metadata.is_dir()
    } else {
        metadata.is_file()
    }
}

enum UploadTarget {
    Send {
        peer: NodeId,
        name: String,
        expected: String,
    },
    Resume {
        task_id: String,
    },
}

enum UploadWriter {
    New(UploadSpool),
    Resume(SpoolFile),
}

struct Upload {
    source: Option<UploadWriter>,
    pending: Vec<InputData>,
    target: UploadTarget,
    size: u64,
    received: u64,
}

impl Upload {
    async fn flush_batch(&mut self) -> ApiResult<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let mut source = self.source.take().expect("upload spool");
        let frames = std::mem::take(&mut self.pending);
        self.source = Some(
            disk_job(move || {
                for frame in frames {
                    match &mut source {
                        UploadWriter::New(spool) => spool.append(frame.payload()),
                        UploadWriter::Resume(spool) => spool.append(frame.payload()),
                    }
                    .map_err(staging_io)?;
                }
                Ok(source)
            })
            .await?,
        );
        Ok(())
    }
}

struct Download {
    source: Staged,
    receipt: FileReceipt,
    sent: u64,
    read: Option<tokio::task::JoinHandle<ApiResult<ReadBatch>>>,
    ready: ReadBatch,
}

/// The stable task ID is for display only. Both observations and teardown
/// use the capability issued synchronously with this send, even after a retry.
struct UploadAttempt {
    id: String,
    files: Arc<crate::native_file_transfer::NativeFiles>,
    attempt: file_transfer::SendAttempt,
}

impl Drop for UploadAttempt {
    fn drop(&mut self) {
        self.files.tasks.cancel_attempt(&self.attempt);
    }
}

enum Resource {
    Terminal(TerminalSession),
    Forward {
        owner: NativeStream,
        entry: ForwardRuleSummary,
    },
    Upload(Upload),
    SendingFile {
        owner: UploadAttempt,
        new_offer: Option<file_transfer::FileOffer>,
        reported: Option<(u64, tokio::time::Instant)>,
        outcome: Option<LocalApiUploadOutcome>,
    },
    Download(Download),
}

enum Output {
    Bytes(Vec<u8>),
    Progress { completed: u64, total: u64 },
    Complete(Option<i32>),
}

fn upload_outcome(
    task: file_transfer::FileTaskStatus,
    new_offer: Option<&file_transfer::FileOffer>,
) -> LocalApiUploadOutcome {
    use LocalApiUploadOutcome as Outcome;

    match (task.state, task.error) {
        (FileState::Complete, _) => match task.receipt.filter(|receipt| {
            // Native settlement checks the original offer on resume, even if a
            // saved receipt made the replacement source entirely unnecessary.
            receipt.id == task.id
                && receipt.size == task.size
                && new_offer.is_none_or(|offer| {
                    file_transfer::SendError::receipt(offer, receipt.clone()).is_ok()
                })
        }) {
            Some(receipt) => Outcome::Completed { receipt },
            _ => Outcome::Unconfirmed {
                detail: "No matching save receipt for this upload.".into(),
            },
        },
        (FileState::Paused, reason) => Outcome::Paused {
            detail: reason.map_or_else(
                || "Transfer paused. Resume the original task.".into(),
                |error| error.to_string(),
            ),
        },
        (FileState::Cancelled, _) => Outcome::Cancelled {
            detail: "Transfer cancelled.".into(),
        },
        (FileState::NotSent, reason) => {
            let code = reason.unwrap_or(FileError::NotSent);
            Outcome::NotSent {
                code,
                detail: code.to_string(),
            }
        }
        (FileState::Failed, Some(code)) => Outcome::Failed {
            code,
            detail: code.to_string(),
        },
        (FileState::ResultUnconfirmed, _) => Outcome::Unconfirmed {
            detail: "Save not confirmed. Check the original task before sending again.".into(),
        },
        _ => Outcome::Unconfirmed {
            detail: "No definitive transfer result available.".into(),
        },
    }
}

impl Resource {
    async fn stop(&mut self, graceful: bool) {
        match self {
            Self::Terminal(session) => session.stop(graceful).await,
            Self::Forward { owner, .. } => owner.stop(graceful).await,
            Self::Upload(_) | Self::SendingFile { .. } | Self::Download(_) => {}
        }
    }

    fn open_meta(&self) -> StreamOpenMeta {
        match self {
            Self::Terminal(session) => StreamOpenMeta::Terminal {
                workspace: session.retained.clone(),
            },
            Self::Forward { entry, .. } => StreamOpenMeta::Forward {
                entry: entry.clone(),
            },
            Self::Upload(_) | Self::SendingFile { .. } => StreamOpenMeta::Upload,
            Self::Download(download) => StreamOpenMeta::Download {
                receipt: download.receipt.clone(),
            },
        }
    }

    async fn next_output(&mut self) -> ApiResult<Output> {
        match self {
            Self::Terminal(session) => session.next_output().await,
            Self::Download(download) => {
                if download.sent == download.receipt.size {
                    return Ok(Output::Complete(None));
                }
                if download.ready.is_empty() {
                    // A control frame may win select! Keep the same job and
                    // its wiping owners until the batch is fully consumed.
                    if download.read.is_none() {
                        let len = (download.receipt.size - download.sent)
                            .min((FILE_CHUNK * BATCH_FRAMES) as u64)
                            as usize;
                        let permit = disk_permit().await;
                        download.read =
                            Some(download.source.spawn_read(permit, download.sent, len));
                    }
                    let read = download.read.as_mut().expect("pending download read").await;
                    download.read = None;
                    download.ready =
                        read.map_err(|_| error(Code::Internal, "file staging worker stopped"))??;
                }
                let mut bytes = download.ready.pop_front().expect("nonempty read batch");
                download.sent += bytes.len() as u64;
                Ok(Output::Bytes(std::mem::take(&mut *bytes)))
            }
            Self::SendingFile {
                owner,
                new_offer,
                reported,
                outcome,
                ..
            } => loop {
                let tasks = &owner.files.tasks;
                let revision = tasks.revision();
                let Some(task) = tasks.attempt_status(&owner.attempt) else {
                    *outcome = Some(LocalApiUploadOutcome::Unconfirmed {
                        detail: "File transfer task disappeared.".into(),
                    });
                    return Ok(Output::Complete(None));
                };
                if !task.state.active() {
                    *outcome = Some(upload_outcome(task, new_offer.as_ref()));
                    return Ok(Output::Complete(None));
                }
                let now = tokio::time::Instant::now();
                let changed = tasks.changed_since(revision);
                if let Some((bytes, deadline)) = *reported {
                    if bytes == task.bytes {
                        changed.await;
                        continue;
                    }
                    if now < deadline {
                        tokio::select! {
                            _ = changed => {}
                            _ = tokio::time::sleep_until(deadline) => {}
                        }
                        continue;
                    }
                }
                *reported = Some((task.bytes, now + Duration::from_millis(300)));
                return Ok(Output::Progress {
                    completed: task.bytes,
                    total: task.size,
                });
            },
            Self::Forward { owner, .. } => {
                owner
                    .client
                    .wait_forwarding_stopped(owner.id())
                    .await
                    .map_err(failed("foreground forwarding listener failed"))?;
                Ok(Output::Complete(None))
            }
            Self::Upload(_) => std::future::pending().await,
        }
    }

    async fn input(&mut self, frame: InputData, client: &Arc<NativeClient>) -> ApiResult<()> {
        let bytes = frame.payload();
        match self {
            Self::Upload(_) if bytes.is_empty() => self.finish_upload(client).await,
            // Older clients may still send an empty trailer, even though
            // sending now starts as soon as the declared byte count is met.
            Self::SendingFile { .. } if bytes.is_empty() => Ok(()),
            Self::Upload(upload) if bytes.len() <= FILE_CHUNK => {
                let received = upload
                    .received
                    .checked_add(bytes.len() as u64)
                    .filter(|&received| received <= upload.size)
                    .ok_or_else(|| invalid("upload exceeded its declared size"))?;
                upload.pending.push(frame);
                if upload.pending.len() == BATCH_FRAMES && received < upload.size {
                    upload.flush_batch().await?;
                }
                upload.received = received;
                if received == upload.size {
                    self.finish_upload(client).await?;
                }
                Ok(())
            }
            _ => Err(invalid(
                "unexpected binary data or LocalAPI stream chunk is too large",
            )),
        }
    }

    async fn finish_upload(&mut self, client: &Arc<NativeClient>) -> ApiResult<()> {
        let Self::Upload(upload) = self else {
            return Err(invalid("stream is not accepting an upload"));
        };
        if upload.received != upload.size {
            return Err(invalid("upload length does not match the declared file"));
        }
        upload.flush_batch().await?;
        let source = upload.source.take().expect("upload spool");
        // Sealing can be slow. Only fence the actual SDK handoff against
        // migration, so the attempt and its task table cannot be separated.
        let (owner, new_offer) = match &mut upload.target {
            UploadTarget::Resume { task_id } => {
                let UploadWriter::Resume(spool) = source else {
                    unreachable!("resume uses ordinary staging")
                };
                let _transition = client.migration.transition.lock().await;
                let attempt = client
                    .continue_file_from_source_attempt(task_id, upload.size, Staged::from(spool))
                    .await
                    .map_err(failed("could not resume the file transfer"))?;
                let owner = UploadAttempt {
                    id: std::mem::take(task_id),
                    files: client.runtime().files.clone(),
                    attempt,
                };
                (owner, None)
            }
            UploadTarget::Send {
                peer,
                name,
                expected,
            } => {
                let UploadWriter::New(spool) = source else {
                    unreachable!("new sends own a private upload spool")
                };
                let size = upload.size;
                let declaration = expected.clone();
                let sealed = disk_job(move || {
                    spool.seal(size, &declaration).map_err(|err| {
                        if err.kind() == io::ErrorKind::InvalidData {
                            invalid("upload SHA-256 does not match the declared file")
                        } else {
                            staging_io(err)
                        }
                    })
                })
                .await?;
                let _transition = client.migration.transition.lock().await;
                let (id, attempt) = client
                    .start_sealed_file(commands::endpoint(*peer)?, name.clone(), sealed)
                    .await
                    .map_err(failed("could not start the peer file transfer"))?;
                let offer = file_transfer::FileOffer {
                    id: id.clone(),
                    name: std::mem::take(name),
                    size: upload.size,
                    sha256: std::mem::take(expected),
                    selected_destination: false,
                    tree_entries: None,
                };
                let owner = UploadAttempt {
                    id,
                    files: client.runtime().files.clone(),
                    attempt,
                };
                (owner, Some(offer))
            }
        };
        *self = Self::SendingFile {
            owner,
            new_offer,
            reported: None,
            outcome: None,
        };
        Ok(())
    }
}

struct WorkspaceGuard {
    client: Arc<NativeClient>,
    address: iroh::EndpointAddr,
    workspace: Option<String>,
    cleanup: Option<TaskTrackerToken>,
}

impl WorkspaceGuard {
    fn disarm(&mut self) {
        self.workspace = None;
    }

    fn schedule_end(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let workspace = self.workspace.take()?;
        let cleanup = self.cleanup.take().expect("workspace cleanup reservation");
        let client = self.client.clone();
        let address = self.address.clone();
        Some(tokio::spawn(async move {
            let _cleanup = cleanup;
            end_workspace(&client, address, workspace).await;
        }))
    }

    async fn end(&mut self) {
        if let Some(task) = self.schedule_end() {
            let _ = task.await;
        }
    }
}

impl Drop for WorkspaceGuard {
    fn drop(&mut self) {
        if let Some(task) = self.schedule_end() {
            drop(task); // Cleanup retains its reservation if the connection task is aborted.
        }
    }
}

async fn end_workspace(client: &NativeClient, address: iroh::EndpointAddr, workspace: String) {
    if !matches!(
        tokio::time::timeout(
            WRITE_TIMEOUT,
            client.request_terminal(address, TerminalRequest::End { workspace })
        )
        .await,
        Ok(Ok(_))
    ) {
        tracing::debug!("could not confirm LocalAPI terminal workspace removal");
    }
}

// The existing terminal protocol carries PTY keystrokes, not process stdin.
// Put the command behind a pipe and send ASCII records through the PTY, so
// binary input and explicit EOF do not depend on the terminal's line settings.
const COMMAND_RUNNER: &str = concat!(
    r#"stty icanon -echo -opost || exit; printf '\036%s:R\037' "$1"; "#,
    r#"encoded=; while IFS= read -r line && [ "$line" != . ]; do encoded+="$line"; done; "#,
    r#"command=$(printf %s "$encoded" | base64 -d; printf .); unset encoded; "#,
    r#"stdin_records() { while IFS= read -r line && [ "$line" != . ]; do "#,
    // Each line is a complete record. A persistent decoder can buffer short
    // writes until the next block or EOF, even if the record is padded.
    r#"base64 -d <<< "$line" || return; done; }; "#,
    r#"exec 3<&0; /bin/sh -c "${command%.}" < <(stdin_records <&3) 3<&-; "#,
    r#"status=$?; printf '\036%s:%s\037' "$1" "$status"; "#,
    // Keep the tmux pane alive until LocalAPI acknowledges the exit by ending it.
    "exec /bin/sleep infinity",
);

fn command_bootstrap(nonce: &str) -> Vec<u8> {
    // The launcher is fixed. User commands go in separate base64 records,
    // so they cannot alter startup, the stdin pump, or the exit-status wrapper.
    let script = COMMAND_RUNNER.replace('\'', "'\\''");
    format!(" exec /bin/bash --noprofile --norc -c '{script}' miocube-cli {nonce}\n").into_bytes()
}

async fn terminal_records(client: &NativeClient, id: &str, bytes: &[u8]) -> ApiResult<()> {
    // Records stay below the PTY's canonical line limit even after encoding.
    for chunk in bytes.chunks(768) {
        let mut line = STANDARD.encode(chunk).into_bytes();
        line.push(b'\n');
        send_terminal_input(client, id, TerminalInput::Bytes { data: line }).await?;
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum CommandMarker {
    Ready,
    Exited(i32),
}

struct CommandOutput {
    prefix: Vec<u8>,
    pending: Vec<u8>,
    exit_code: Option<i32>,
}

impl CommandOutput {
    fn new(nonce: &str) -> Self {
        Self {
            prefix: format!("\x1e{nonce}:").into_bytes(),
            pending: Vec::new(),
            exit_code: None,
        }
    }

    fn push(&mut self, data: &[u8]) -> ApiResult<(Vec<u8>, Option<CommandMarker>)> {
        self.pending.extend_from_slice(data);
        if let Some(start) = self
            .pending
            .windows(self.prefix.len())
            .position(|s| s == self.prefix)
        {
            let mut record = self.pending.split_off(start);
            let output = std::mem::take(&mut self.pending);
            let payload = &record[self.prefix.len()..];
            let Some(end) = payload.iter().position(|&b| b == 0x1f) else {
                if payload.len() > 3 {
                    return Err(error(Code::Conflict, "invalid remote terminal result"));
                }
                self.pending = record;
                return Ok((output, None));
            };
            let marker = match &payload[..end] {
                b"R" => CommandMarker::Ready,
                code if (1..=3).contains(&code.len()) && code.iter().all(u8::is_ascii_digit) => {
                    let code = std::str::from_utf8(code)
                        .expect("ASCII digits")
                        .parse::<u8>()
                        .map_err(|_| error(Code::Conflict, "invalid remote exit status"))?;
                    CommandMarker::Exited(i32::from(code))
                }
                _ => return Err(error(Code::Conflict, "invalid remote terminal result")),
            };
            record.drain(..self.prefix.len() + end + 1);
            self.pending = record;
            return Ok((output, Some(marker)));
        }
        // Preserve only a suffix that could start a split sentinel.
        let keep = (1..self.prefix.len().min(self.pending.len() + 1))
            .rev()
            .find(|&len| self.pending.ends_with(&self.prefix[..len]))
            .unwrap_or(0);
        let suffix = self.pending.split_off(self.pending.len() - keep);
        Ok((std::mem::replace(&mut self.pending, suffix), None))
    }
}

struct TerminalSession {
    owner: NativeStream,
    workspace: Option<WorkspaceGuard>,
    retained: Option<String>,
    command: Option<CommandOutput>,
}

impl TerminalSession {
    async fn read(&self) -> ApiResult<Option<Vec<u8>>> {
        use crate::native_terminal::TerminalRead;
        loop {
            match self
                .owner
                .client
                .read_terminal_output(self.owner.id(), Duration::from_secs(5))
                .await
                .map_err(failed("remote terminal ended"))?
            {
                TerminalRead::Pending => continue,
                TerminalRead::Message(TerminalOutput::Bytes { data }) => return Ok(Some(data)),
                TerminalRead::Message(TerminalOutput::Detached)
                | TerminalRead::Ended { failed: false } => return Ok(None),
                TerminalRead::Ended { failed: true } => {
                    return Err(error(
                        Code::Conflict,
                        "remote terminal ended before detaching",
                    ));
                }
            }
        }
    }

    async fn start_command(&mut self, command: &str) -> ApiResult<()> {
        let nonce = format!("{:032x}", rand::random::<u128>());
        let mut output = CommandOutput::new(&nonce);
        terminal_input(
            &self.owner,
            TerminalInput::Bytes {
                data: command_bootstrap(&nonce),
            },
        )
        .await?;
        tokio::time::timeout(WRITE_TIMEOUT, async {
            while let Some(bytes) = self.read().await? {
                if output.push(&bytes)?.1 == Some(CommandMarker::Ready) {
                    return Ok(());
                }
            }
            Err(error(
                Code::Conflict,
                "remote terminal ended before command startup",
            ))
        })
        .await
        .map_err(|_| error(Code::TimedOut, "remote command startup timed out"))??;
        terminal_records(&self.owner.client, self.owner.id(), command.as_bytes()).await?;
        terminal_input(
            &self.owner,
            TerminalInput::Bytes {
                data: b".\n".to_vec(),
            },
        )
        .await?;
        self.command = Some(output);
        Ok(())
    }

    fn opened(&mut self) {
        if self.command.is_none()
            && let Some(mut workspace) = self.workspace.take()
        {
            // Interactive workspaces persist once the client learns it opened.
            workspace.disarm();
        }
    }

    async fn stop(&mut self, graceful: bool) {
        self.owner.stop(graceful && self.command.is_none()).await;
        if let Some(workspace) = &mut self.workspace {
            workspace.end().await;
        }
    }

    async fn next_output(&mut self) -> ApiResult<Output> {
        loop {
            if let Some(code) = self.command.as_ref().and_then(|command| command.exit_code) {
                return Ok(Output::Complete(Some(code)));
            }
            let bytes = self.read().await?;
            match (&mut self.command, bytes) {
                (None, Some(bytes)) => return Ok(Output::Bytes(bytes)),
                (None, None) => return Ok(Output::Complete(None)),
                (Some(_), None) => {
                    return Err(error(
                        Code::Conflict,
                        "remote terminal ended without an exit status",
                    ));
                }
                (Some(command), Some(bytes)) => {
                    let (output, marker) = command.push(&bytes)?;
                    if let Some(CommandMarker::Exited(code)) = marker {
                        command.exit_code = Some(code);
                    }
                    if !output.is_empty() {
                        return Ok(Output::Bytes(output));
                    }
                }
            }
        }
    }

    fn stdin_eof(&self) -> InputWrite {
        self.write(TerminalInput::Bytes {
            data: b".\n".to_vec(),
        })
    }

    fn write(&self, message: TerminalInput) -> InputWrite {
        let client = self.owner.client.clone();
        let id = self.owner.id().to_owned();
        Box::pin(async move { send_terminal_input(&client, &id, message).await })
    }

    fn input(&self, bytes: &[u8]) -> InputWrite {
        if self.command.is_none() {
            return self.write(TerminalInput::Bytes {
                data: bytes.to_vec(),
            });
        }
        let client = self.owner.client.clone();
        let id = self.owner.id().to_owned();
        let complete = Zeroizing::new(bytes.to_vec());
        Box::pin(async move { terminal_records(&client, &id, &complete).await })
    }
}

async fn terminal_input(owner: &NativeStream, input: TerminalInput) -> ApiResult<()> {
    send_terminal_input(&owner.client, owner.id(), input).await
}

async fn send_terminal_input(
    client: &NativeClient,
    id: &str,
    input: TerminalInput,
) -> ApiResult<()> {
    tokio::time::timeout(WRITE_TIMEOUT, client.send_terminal(id, input))
        .await
        .map_err(|_| error(Code::TimedOut, "remote terminal input is blocked"))?
        .map_err(failed("could not send terminal input"))
}

impl LocalApiServer {
    fn file_staging_directory(&self) -> ApiResult<PathBuf> {
        self.store
            .file_staging_directory(&self.data_dir)
            .map_err(|_| error(Code::Internal, "could not resolve CLI file staging"))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn serve_dedicated<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        stream: &mut S,
        reader: &mut FrameReader,
        authenticate: &mut impl FnMut(&S, Option<&str>) -> Result<LocalApiConnectionContext, IpcError>,
        opener: LocalApiConnectionContext,
        tier: LocalApiAccessTier,
        shutdown: &CancellationToken,
        request_id: u64,
        spec: &LocalApiStreamSpec,
        operator_epoch: CancellationToken,
        lease: ConnectionLeaseGuard,
    ) -> Result<(), IpcError> {
        let active = match self.active().await {
            Ok(active) => active,
            Err(err) => return respond(stream, request_id, err.into()).await,
        };
        let revoked = async {
            if tier == Operator {
                operator_epoch.cancelled().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::pin!(revoked);
        let stream_id = lease.connection_id();
        if let Err(err) = lease.acquire_stream() {
            return respond(
                stream,
                request_id,
                error(Code::Busy, err.description()).into(),
            )
            .await;
        }

        // A disconnect while dialing must also drop any already acquired SDK
        // resource. The RAII guard is constructed before the next await.
        let cancel = shutdown.child_token();
        let _cancel_on_close = cancel.clone().drop_guard();
        let accept_half_close = matches!(
            spec,
            LocalApiStreamSpec::Terminal {
                command: Some(_),
                ..
            } | LocalApiStreamSpec::FileSend { .. }
                | LocalApiStreamSpec::FileResume { .. }
        );
        let mut transport_eof = false;
        let prepared = self.prepare_stream(&active, spec, &cancel);
        tokio::pin!(prepared);
        let mut resource = loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return Ok(()),
                _ = active.cancel.cancelled() => return Ok(()),
                _ = &mut revoked => return respond(stream, request_id, error(Code::PermissionDenied, "operator changed").into()).await,
                frame = next_input_frame(stream, reader, transport_eof) => {
                    if matches!(frame?, InputFrame::Eof) && accept_half_close {
                        transport_eof = true;
                    } else {
                        return Ok(());
                    }
                }
                ready = &mut prepared => break match ready {
                    Ok(resource) => resource,
                    Err(err) => return respond(stream, request_id, err.into()).await,
                },
            }
        };
        // Full open and pump writes are separately cancellable. Closing the
        // transport cannot silently commit ownership of a new workspace.
        let pump = async {
            if tier == Operator && operator_epoch.is_cancelled() {
                respond(
                    stream,
                    request_id,
                    error(Code::PermissionDenied, "operator changed").into(),
                )
                .await?;
                return Ok(StreamEnd::Disconnect);
            }
            send_event(
                stream,
                LocalApiEvent::StreamOpened {
                    request_id,
                    stream_id,
                },
            )
            .await?;
            respond(
                stream,
                request_id,
                Response::StreamOpened {
                    stream_id,
                    meta: resource.open_meta(),
                },
            )
            .await?;
            if let Resource::Terminal(session) = &mut resource {
                session.opened();
            }
            if matches!(&resource, Resource::Upload(upload) if upload.size == 0)
                && let Err(Failure(code, _)) = resource.finish_upload(&active.client).await
            {
                return Ok(StreamEnd::error(code));
            }
            if transport_eof && matches!(resource, Resource::Upload(_)) {
                return Ok(StreamEnd::error(Code::InvalidArgument));
            }
            // Keep at most one terminal write outstanding while still
            // draining remote output. An EOF record goes behind any data.
            let mut stdin_closed = transport_eof;
            let mut resize_id = None;
            let mut queued = None;
            let mut input = match &resource {
                Resource::Terminal(session) if stdin_closed && session.command.is_some() => {
                    Some(session.stdin_eof())
                }
                _ => None,
            };
            let mut announced = false;
            loop {
                if !announced && let Resource::SendingFile { owner, .. } = &resource {
                    send_event(
                        stream,
                        LocalApiEvent::FileUploadStarted {
                            stream_id,
                            task_id: owner.id.clone(),
                        },
                    )
                    .await?;
                    announced = true;
                }
                tokio::select! {
                    biased;
                    _ = active.cancel.cancelled() => return Ok(StreamEnd::error(Code::Cancelled)),
                    _ = &mut revoked => return Ok(StreamEnd::error(Code::PermissionDenied)),
                    written = wait_input(&mut input), if input.is_some() => {
                        input = None;
                        if let Some(id) = resize_id.take() {
                            let reply = written.map(|()| Response::Ok).unwrap_or_else(Response::from);
                            respond(stream, id, reply).await?;
                        } else if let Err(Failure(code, _)) = written {
                            return Ok(StreamEnd::error(code));
                        }
                    }
                    frame = async {
                        match queued.take() {
                            Some(frame) => Ok(frame),
                            None => next_input_frame(stream, reader, transport_eof).await,
                        }
                    }, if input.is_none() || queued.is_none() => {
                        let frame = frame?;
                        // One lookahead slot lets an interactive close interrupt a
                        // blocked write. Never reorder bytes, resize or command EOF.
                        if input.is_some() {
                            let close = match &frame {
                                InputFrame::Disconnected => return Ok(StreamEnd::Disconnect),
                                InputFrame::Eof => !accept_half_close,
                                InputFrame::Record(FrameKind::ControlJson, raw) if !accept_half_close =>
                                    matches!(decode_envelope(raw)?.request, Request::StreamClose { stream_id: target } if target == stream_id),
                                _ => false,
                            };
                            if !close {
                                queued = Some(frame);
                                continue;
                            }
                        }
                        let (kind, payload) = match frame {
                            InputFrame::Record(kind, payload) => (kind, payload),
                            InputFrame::Disconnected => return Ok(StreamEnd::Disconnect),
                            InputFrame::Eof => {
                                transport_eof = true;
                                match &resource {
                                    Resource::Terminal(session) if session.command.is_some() => {
                                        if !stdin_closed {
                                            stdin_closed = true;
                                            input = Some(session.stdin_eof());
                                        }
                                        continue;
                                    }
                                    Resource::Upload(_) => return Ok(StreamEnd::error(Code::InvalidArgument)),
                                    Resource::SendingFile { .. } => continue,
                                    _ => return Ok(StreamEnd::Disconnect),
                                }
                            }
                        };
                        let (operator, epoch) = tokio::select! {
                            biased;
                            _ = active.cancel.cancelled() => return Ok(StreamEnd::error(Code::Cancelled)),
                            _ = &mut revoked => return Ok(StreamEnd::error(Code::PermissionDenied)),
                            snapshot = self.admission_snapshot() => snapshot,
                        };
                        let current = authenticate(stream, operator.as_deref())?;
                        let current_tier = self.admission_tier(&current, operator.as_deref()).await;
                        if current.caller_id != opener.caller_id || current_tier == ReadOnly
                            || (tier == Operator && operator_epoch.is_cancelled())
                            || (current_tier == Operator && epoch.is_cancelled())
                        {
                            return Ok(StreamEnd::error(Code::PermissionDenied));
                        }
                        match kind {
                            FrameKind::BinaryPayload => {
                                let frame = BinaryFrame::decode_owned(payload)?;
                                if frame.channel != BinaryChannelKind::LocalApiStream {
                                    return Err(protocol("unexpected LocalAPI binary channel"));
                                }
                                if let Resource::Terminal(session) = &resource {
                                    if stdin_closed || frame.payload().len() > terminal::MAX_BYTES {
                                        return Ok(StreamEnd::error(Code::InvalidArgument));
                                    }
                                    input = Some(session.input(frame.payload()));
                                } else if let Err(Failure(code, _)) = resource.input(frame, &active.client).await {
                                    return Ok(StreamEnd::error(code));
                                }
                            }
                            FrameKind::ControlJson => {
                                let LocalApiEnvelope { request_id, request } = decode_envelope(&payload)?;
                                drop(payload);
                                let grant = match self.control().authorize(current_tier, request) {
                                    Ok(grant) => grant,
                                    Err(_) => return Ok(StreamEnd::error(Code::PermissionDenied)),
                                };
                                let result = match (&grant.request, &mut resource) {
                                    (Request::StreamResize { stream_id: target, cols, rows }, Resource::Terminal(session)) if *target == stream_id => {
                                        match terminal::validate_size(*cols, *rows) {
                                            Ok(()) => {
                                                resize_id = Some(request_id);
                                                input = Some(session.write(TerminalInput::Resize { columns: *cols, rows: *rows }));
                                                continue;
                                            }
                                            Err(_) => Err(invalid("invalid terminal size")),
                                        }
                                    }
                                    (Request::StreamClose { stream_id: target }, Resource::Terminal(session))
                                        if *target == stream_id && session.command.is_some() =>
                                    {
                                        if !stdin_closed {
                                            stdin_closed = true;
                                            input = Some(session.stdin_eof());
                                        }
                                        Ok(())
                                    }
                                    (Request::StreamClose { stream_id: target }, Resource::Upload(_)) if *target == stream_id => {
                                        resource.finish_upload(&active.client).await
                                    }
                                    (Request::StreamClose { stream_id: target }, Resource::Download(_) | Resource::SendingFile { .. }) if *target == stream_id => {
                                        respond(stream, request_id, Response::Ok).await?;
                                        return Ok(StreamEnd::error(Code::Cancelled));
                                    }
                                    (Request::StreamClose { stream_id: target }, _) if *target == stream_id => {
                                        respond(stream, request_id, Response::Ok).await?;
                                        return Ok(StreamEnd::Closed { error: None, exit_code: None });
                                    }
                                    _ => Err(invalid("only resize or close for this stream is allowed")),
                                };
                                let close = matches!(grant.request, Request::StreamClose { stream_id: target } if target == stream_id);
                                let failure = result.as_ref().err().map(|Failure(code, _)| *code);
                                respond(stream, request_id, result.map(|()| Response::Ok).unwrap_or_else(Response::from)).await?;
                                if close && let Some(code) = failure {
                                    return Ok(StreamEnd::error(code));
                                }
                            }
                        }
                    }
                    output = resource.next_output() => match output {
                        Ok(Output::Bytes(bytes)) => send_binary(stream, bytes).await?,
                        Ok(Output::Progress { completed, total }) => send_event(stream, LocalApiEvent::Progress {
                            request_id, completed, total: Some(total), message: "Sending file".to_owned(),
                        }).await?,
                        Ok(Output::Complete(exit_code)) => return Ok(StreamEnd::Closed { error: None, exit_code }),
                        Err(Failure(code, _)) => return Ok(StreamEnd::error(code)),
                    },
                }
            }
        };
        let result: Result<StreamEnd, IpcError> = tokio::select! {
            biased;
            _ = shutdown.cancelled() => Ok(StreamEnd::Disconnect),
            // Also cover waits inside a pump branch (disk permits, reads and
            // socket writes). A partial wire record cannot be followed by an
            // error frame; retire the transport and release its native owner.
            _ = active.cancel.cancelled() => Ok(StreamEnd::Disconnect),
            _ = operator_epoch.cancelled(), if tier == Operator => Ok(StreamEnd::Disconnect),
            result = pump => result,
        };
        let graceful = matches!(&result, Ok(StreamEnd::Closed { error: None, .. }));
        let upload = match &mut resource {
            Resource::SendingFile { owner, outcome, .. } => {
                let task_id = owner.id.clone();
                Some(LocalApiEvent::FileUploadOutcome {
                    stream_id,
                    task_id,
                    outcome: outcome
                        .take()
                        .unwrap_or_else(|| LocalApiUploadOutcome::Unconfirmed {
                            detail: "Stream stopped before the transfer result was known.".into(),
                        }),
                })
            }
            _ => None,
        };
        resource.stop(graceful).await;
        drop(resource);
        drop(lease);
        match result? {
            StreamEnd::Disconnect => Ok(()),
            StreamEnd::Closed { error, exit_code } => {
                if let Some(event) = upload {
                    send_event(stream, event).await?;
                }
                send_event(
                    stream,
                    LocalApiEvent::StreamClosed {
                        stream_id,
                        error,
                        exit_code,
                    },
                )
                .await
            }
        }
    }

    fn managed_file_hooks(&self) -> Option<&dyn LocalApiHostHooks> {
        (self.host_mode == LocalApiHostMode::WindowsService)
            .then(|| self.host_hooks.as_deref())
            .flatten()
    }

    async fn prepare_upload(&self, target: UploadTarget, size: u64) -> ApiResult<Resource> {
        let dir = self.file_staging_directory()?;
        let budget = self.spool_budget;
        // Neither upload publishes the staging path. Both spool constructors
        // tie the bytes to the open handle, including during source reselection.
        let new = matches!(target, UploadTarget::Send { .. });
        let source = disk_job(move || {
            if new {
                UploadSpool::create(&dir, budget).map(UploadWriter::New)
            } else {
                SpoolFile::create_in_with_budget(&dir, budget).map(UploadWriter::Resume)
            }
            .map_err(staging_io)
        })
        .await?;
        Ok(Resource::Upload(Upload {
            source: Some(source),
            pending: Vec::new(),
            target,
            size,
            received: 0,
        }))
    }

    async fn prepare_stream(
        &self,
        active: &Active,
        spec: &LocalApiStreamSpec,
        cancel: &CancellationToken,
    ) -> ApiResult<Resource> {
        let client = &active.client;
        match spec {
            LocalApiStreamSpec::ForwardForeground {
                peer,
                bind_addr,
                target,
                protocol,
            } => {
                let id = commands::resolve(client, peer).await?;
                let (entry, owner) =
                    commands::prepare_host_forward(client.clone(), id, bind_addr, target, protocol)
                        .await?;
                Ok(Resource::Forward { owner, entry })
            }
            LocalApiStreamSpec::Terminal {
                peer,
                workspace,
                command,
                cols,
                rows,
            } => {
                terminal::validate_size(*cols, *rows)
                    .map_err(|_| invalid("invalid terminal size"))?;
                if let Some(command) = command
                    && (command.len() >= terminal::MAX_BYTES || command.contains('\0'))
                {
                    return Err(invalid("invalid terminal command"));
                }
                if command.is_some() && workspace.is_some() {
                    return Err(invalid(
                        "a one-shot command requires a new terminal workspace",
                    ));
                }
                let peer = commands::resolve(client, peer).await?;
                let address = iroh::EndpointAddr::new(commands::endpoint(peer)?);
                let (workspace, guard) = match workspace {
                    Some(workspace) => {
                        terminal::validate_workspace(workspace)
                            .map_err(|_| invalid("invalid terminal workspace"))?;
                        (workspace.clone(), None)
                    }
                    None => {
                        let cleanup = self.lifecycle.reserve_cleanup()?;
                        let opened = client
                            .request_terminal(
                                address.clone(),
                                TerminalRequest::Create { workspace: None },
                            )
                            .await
                            .map_err(failed("could not create the remote terminal workspace"))?;
                        let workspace = opened["workspace"]
                            .as_str()
                            .ok_or_else(|| {
                                error(Code::Internal, "remote terminal did not return a workspace")
                            })?
                            .to_owned();
                        let guard = WorkspaceGuard {
                            client: client.clone(),
                            address: address.clone(),
                            workspace: Some(workspace.clone()),
                            cleanup: Some(cleanup),
                        };
                        (workspace, Some(guard))
                    }
                };
                let attached = client
                    .attach_terminal(address, workspace.clone(), *cols, *rows)
                    .await
                    .map_err(failed("could not attach the remote terminal workspace"))?;
                let mut session = TerminalSession {
                    owner: NativeStream::new(
                        client.clone(),
                        commands::native_id(&attached)?,
                        NativeKind::Terminal,
                    ),
                    workspace: guard,
                    retained: None,
                    command: None,
                };
                session.retained = terminal::retained_workspace(&attached, command.is_some())
                    .map_err(|_| error(Code::Internal, "missing attached terminal workspace"))?;
                if session
                    .retained
                    .as_ref()
                    .is_some_and(|name| *name != workspace)
                {
                    return Err(error(Code::Conflict, "attached terminal workspace changed"));
                }
                if let Some(command) = command {
                    session.start_command(command).await?;
                }
                Ok(Resource::Terminal(session))
            }
            LocalApiStreamSpec::FileSend { total_bytes, .. }
            | LocalApiStreamSpec::FileResume { total_bytes, .. }
                if !local_api_file_fits(*total_bytes) =>
            {
                Err(staging_limit(&SpoolLimit::PerFile))
            }
            LocalApiStreamSpec::FileSend {
                peer,
                relative_name,
                total_bytes,
                sha256_hex,
            } => {
                if !file_transfer::is_basename(relative_name)
                    || relative_name.encode_utf16().count() > file_transfer::MAX_BASENAME
                    || !file_transfer::is_lowercase_hex(sha256_hex, 64)
                {
                    return Err(invalid("invalid file name or SHA-256"));
                }
                self.prepare_upload(
                    UploadTarget::Send {
                        peer: commands::resolve(client, peer).await?,
                        name: relative_name.clone(),
                        expected: sha256_hex.clone(),
                    },
                    *total_bytes,
                )
                .await
            }
            LocalApiStreamSpec::FileResume {
                task_id,
                total_bytes,
            } => {
                if !file_transfer::is_lowercase_hex(task_id, 32) {
                    return Err(invalid("invalid file task ID"));
                }
                let task = client
                    .runtime()
                    .files
                    .tasks
                    .status_for(task_id)
                    .ok_or_else(|| error(Code::NotFound, "send task does not exist"))?;
                if task.direction != "send"
                    || task.directory
                    || !matches!(task.state, FileState::Paused | FileState::ResultUnconfirmed)
                    || task.error == Some(FileError::RestartRequired)
                {
                    return Err(error(Code::Conflict, "not a resumable single-file upload"));
                }
                self.prepare_upload(
                    UploadTarget::Resume {
                        task_id: task_id.clone(),
                    },
                    *total_bytes,
                )
                .await
            }
            LocalApiStreamSpec::FileRecv { task_id } => {
                if !file_transfer::is_lowercase_hex(task_id, 32) {
                    return Err(invalid("invalid file task ID"));
                }
                let runtime = client.runtime();
                let task = runtime
                    .files
                    .tasks
                    .status_for(task_id)
                    .ok_or_else(|| error(Code::NotFound, "receive task does not exist"))?;
                if task.state != FileState::Complete || task.direction != "receive" {
                    return Err(error(Code::Conflict, "receive task is not complete"));
                }
                let receipt = task
                    .receipt
                    .as_ref()
                    .ok_or_else(|| error(Code::Conflict, "receive task has no file receipt"))?;
                if task.directory || !local_api_file_fits(receipt.size) {
                    return Err(invalid(
                        "only regular completed files within the staging limit can be streamed",
                    ));
                }
                if receipt.id != *task_id
                    || receipt.size != task.size
                    || !file_transfer::is_lowercase_hex(&receipt.sha256, 64)
                {
                    return Err(error(Code::Conflict, "invalid saved file receipt"));
                }
                let budget = self.spool_budget;
                let host_file = if let Some(hooks) = self.managed_file_hooks() {
                    let hook_cancel = cancel.child_token();
                    let _stop_hook = hook_cancel.clone().drop_guard();
                    let (writer, reader) = tokio::io::duplex(FILE_CHUNK);
                    if let Some(write) = hooks.stage_cli_receive_into(
                        task_id,
                        receipt,
                        Box::new(writer),
                        hook_cancel.clone(),
                    ) {
                        let collect = collect_receive(
                            reader,
                            self.file_staging_directory()?,
                            receipt,
                            budget,
                        );
                        let ((), source) = tokio::try_join!(write, collect)?;
                        return Ok(Resource::Download(Download {
                            source,
                            receipt: receipt.clone(),
                            sent: 0,
                            read: None,
                            ready: VecDeque::new(),
                        }));
                    }
                    // Legacy hook: two distinct objects require two charges.
                    let dir = self.file_staging_directory()?;
                    let size = receipt.size;
                    let permit = disk_permit().await;
                    let file = tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        HostFile::for_receive(&dir, size, budget)
                    })
                    .await
                    .map_err(|_| error(Code::Internal, "file staging worker stopped"))??;
                    hooks
                        .stage_cli_receive_file(task_id, receipt, &file.path, hook_cancel)
                        .ok_or_else(|| {
                            error(
                                Code::Unsupported,
                                "the host does not support CLI file downloads",
                            )
                        })?
                        .await?;
                    Some(file)
                } else {
                    None
                };
                let path = if let Some(file) = &host_file {
                    file.path.as_path()
                } else {
                    task.saved_receive_path().ok_or_else(|| {
                        error(Code::Conflict, "receive task has no saved file location")
                    })?
                }
                .to_owned();
                let receipt = receipt.clone();
                let expected = receipt.clone();
                let dir = self.file_staging_directory()?;
                let copy_cancel = cancel.child_token();
                let _abort_copy = copy_cancel.clone().drop_guard();
                // Serve only a private snapshot matching the receipt, never
                // directly from the path stored by the receiver.
                let permit = disk_permit().await;
                let source = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    let _host_file = host_file;
                    stage_receive(&dir, &path, &expected, copy_cancel, budget)
                })
                .await
                .map_err(|_| error(Code::Internal, "file staging worker stopped"))??;
                Ok(Resource::Download(Download {
                    source,
                    receipt,
                    sent: 0,
                    read: None,
                    ready: VecDeque::new(),
                }))
            }
        }
    }
}

async fn collect_receive(
    mut reader: tokio::io::DuplexStream,
    dir: PathBuf,
    receipt: &FileReceipt,
    budget: &'static SpoolBudget,
) -> ApiResult<Staged> {
    use tokio::io::AsyncReadExt as _;

    let mismatch = || error(Code::Conflict, "saved file does not match the receipt");
    let mut spool = disk_job(move || UploadSpool::create(&dir, budget).map_err(staging_io)).await?;
    let mut remaining = receipt.size;
    while remaining > 0 {
        let len = remaining.min((FILE_CHUNK * BATCH_FRAMES) as u64) as usize;
        let mut bytes = Zeroizing::new(vec![0; len]);
        reader
            .read_exact(&mut bytes)
            .await
            .map_err(|_| mismatch())?;
        spool = disk_job(move || {
            spool.append(&bytes).map_err(staging_io)?;
            Ok(spool)
        })
        .await?;
        remaining -= len as u64;
    }
    if reader.read(&mut [0]).await.map_err(staging_io)? != 0 {
        return Err(mismatch());
    }
    let size = receipt.size;
    let expected = receipt.sha256.clone();
    disk_job(move || {
        spool
            .seal(size, &expected)
            .and_then(|sealed| sealed.verify())
            .map(Staged::from)
            .map_err(|err| match err.kind() {
                io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => mismatch(),
                _ => staging_io(err),
            })
    })
    .await
}

pub(super) fn stage_receive(
    dir: &Path,
    path: &Path,
    receipt: &miocube_types::files::FileReceipt,
    cancel: CancellationToken,
    budget: &'static SpoolBudget,
) -> ApiResult<Staged> {
    use std::io::Read as _;
    let mismatch = || {
        error(
            Code::Conflict,
            "the saved file no longer matches its receive receipt",
        )
    };
    #[cfg(unix)]
    let mut file = {
        use rustix::fs::{Mode, OFlags, open};
        std::fs::File::from(
            open(
                path,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|err| staging_io(err.into()))?,
        )
    };
    #[cfg(windows)]
    let mut file = {
        use std::os::windows::fs::OpenOptionsExt as _;
        const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(OPEN_REPARSE_POINT)
            .open(path)
            .map_err(staging_io)?
    };
    let metadata = file.metadata().map_err(staging_io)?;
    if !metadata.is_file() || metadata.len() != receipt.size {
        return Err(mismatch());
    }
    let mut spool = SpoolFile::create_in_with_budget(dir, budget).map_err(staging_io)?;
    let mut digest = Sha256::new();
    let mut bytes = Zeroizing::new(vec![0; FILE_CHUNK]);
    while spool.written_len() < receipt.size {
        if cancel.is_cancelled() {
            return Err(error(Code::Cancelled, "file staging was cancelled"));
        }
        let len = (receipt.size - spool.written_len()).min(FILE_CHUNK as u64) as usize;
        file.read_exact(&mut bytes[..len]).map_err(|err| {
            if err.kind() == io::ErrorKind::UnexpectedEof {
                mismatch()
            } else {
                staging_io(err)
            }
        })?;
        digest.update(&bytes[..len]);
        spool.append(&bytes[..len]).map_err(staging_io)?;
    }
    if hex::encode(digest.finalize()) != receipt.sha256
        || file.read(&mut bytes[..1]).map_err(staging_io)? != 0
    {
        return Err(mismatch());
    }
    Ok(Staged::from(spool))
}

enum InputFrame {
    Record(FrameKind, Zeroizing<Vec<u8>>),
    Eof,
    Disconnected,
}

async fn next_input_frame<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    reader: &mut FrameReader,
    transport_eof: bool,
) -> Result<InputFrame, IpcError> {
    if transport_eof {
        // A clean write-half close supplies stdin EOF, but the client can
        // still read results. A zero-byte probe lets a later full disconnect
        // end a quiet command/transfer without putting anything on the wire.
        loop {
            if matches!(stream.write(&[]).now_or_never(), Some(Err(_))) {
                return Ok(InputFrame::Disconnected);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    let frame = reader
        .read_zeroizing_frame_with_limit(stream, FILE_CHUNK + 1)
        .await;
    if matches!(&frame, Err(IpcError::Io(err)) if is_clean_eof(err)) {
        if matches!(stream.write(&[]).now_or_never(), Some(Err(_))) {
            return Ok(InputFrame::Disconnected);
        }
        return Ok(InputFrame::Eof);
    }
    Ok(match connected_frame(frame)? {
        Some((kind, payload)) => InputFrame::Record(kind, payload),
        None => InputFrame::Disconnected,
    })
}

type InputWrite = std::pin::Pin<Box<dyn std::future::Future<Output = ApiResult<()>> + Send>>;

async fn wait_input(input: &mut Option<InputWrite>) -> ApiResult<()> {
    input.as_mut().expect("pending terminal input").await
}

enum StreamEnd {
    Disconnect,
    Closed {
        error: Option<Code>,
        exit_code: Option<i32>,
    },
}

impl StreamEnd {
    fn error(code: Code) -> Self {
        Self::Closed {
            error: Some(code),
            exit_code: None,
        }
    }
}

async fn send_binary<S: AsyncWrite + Unpin>(
    stream: &mut S,
    bytes: Vec<u8>,
) -> Result<(), IpcError> {
    let bytes = Zeroizing::new(bytes);
    local_frame::write_binary_frame_with_timeout(
        stream,
        BinaryChannelKind::LocalApiStream,
        &bytes,
        WRITE_TIMEOUT,
    )
    .await
}

#[cfg(test)]
mod tests {
    #[test]
    fn startup_sweep_reclaims_only_recognizable_file_staging() {
        use super::{HOST_FILE_PREFIX, sweep_file_staging};
        use std::{
            fs,
            time::{Duration, SystemTime},
        };

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let spool = root.join(format!(".miocube-spool-{:032x}.tmp", 1));
        let future = fs::File::create(&spool).unwrap();
        future
            .set_modified(SystemTime::now() + Duration::from_secs(60))
            .unwrap();
        drop(future);
        let committed = root.join(format!("{HOST_FILE_PREFIX}{:032x}", 2));
        let interrupted = root.join(format!("{HOST_FILE_PREFIX}{:032x}", 3));
        let unknown = root.join(format!("{HOST_FILE_PREFIX}{:032x}", 4));
        for dir in [&committed, &interrupted, &unknown] {
            fs::create_dir(dir).unwrap();
        }
        fs::write(committed.join("file"), b"unfinished transfer").unwrap();
        fs::write(
            interrupted.join(format!(".miocube-spool-{:032x}.tmp", 5)),
            b"",
        )
        .unwrap();
        fs::write(unknown.join("unrelated"), b"keep").unwrap();
        fs::write(root.join("management.sqlite"), b"keep").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&unknown, root.join(format!("{HOST_FILE_PREFIX}{:032x}", 6)))
            .unwrap();

        sweep_file_staging(root).unwrap();
        assert!(!spool.exists());
        assert!(!committed.exists());
        assert!(!interrupted.exists());
        assert_eq!(fs::read(unknown.join("unrelated")).unwrap(), b"keep");
        assert_eq!(fs::read(root.join("management.sqlite")).unwrap(), b"keep");
        #[cfg(unix)]
        assert!(
            root.join(format!("{HOST_FILE_PREFIX}{:032x}", 6))
                .is_symlink()
        );
    }

    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn send_and_resume_hold_no_visible_spool_while_batching() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let staging = root.join("staging");
        std::fs::create_dir(&staging).unwrap();
        let client = Arc::new(
            crate::native_pairing::test_delivery::issuer(&root.join("node"))
                .await
                .unwrap(),
        );
        let server = LocalApiServer::unconfigured(
            staging.clone(),
            LocalApiHostMode::UnixDaemon,
            None,
            crate::local_frame::LeaseRegistry::new(),
        );
        let size = (BATCH_FRAMES * FILE_CHUNK + 1) as u64;
        let send = UploadTarget::Send {
            peer: NodeId::from_bytes(*client.address().id.as_bytes()),
            name: "example".into(),
            expected: "0".repeat(64),
        };
        let resume = UploadTarget::Resume {
            task_id: "1".repeat(32),
        };
        let frame = |count| {
            let mut bytes = Zeroizing::new(vec![b'x'; count + 1]);
            bytes[0] = BinaryChannelKind::LocalApiStream as u8;
            BinaryFrame::decode_owned(bytes).unwrap()
        };
        for target in [resume, send] {
            let new = matches!(target, UploadTarget::Send { .. });
            let mut stream = server.prepare_upload(target, size).await.unwrap();
            for _ in 0..BATCH_FRAMES {
                stream.input(frame(FILE_CHUNK), &client).await.unwrap();
            }
            assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 0);
            if new {
                assert!(matches!(
                    stream.input(frame(1), &client).await,
                    Err(Failure(Code::InvalidArgument, message))
                        if message == "upload SHA-256 does not match the declared file"
                ));
            }
            assert!(matches!(stream, Resource::Upload(_)));
        }
        Arc::into_inner(client).unwrap().close().await.unwrap();
    }

    #[tokio::test]
    async fn a_delayed_upload_reads_its_own_result_and_cannot_stop_a_retry() {
        let dir = tempfile::tempdir().unwrap();
        let client = crate::native_pairing::test_delivery::issuer(&dir.path().join("node"))
            .await
            .unwrap();
        let files = client.runtime().files.clone();
        let id = "1".repeat(32);
        let task = file_transfer::FileTaskStatus::new(
            id.clone(),
            "send",
            "peer".into(),
            "example".into(),
            9,
        );
        let (_, first) = files.tasks.begin_send_attempt(task).unwrap();
        let sending = |attempt| Resource::SendingFile {
            owner: UploadAttempt {
                id: id.clone(),
                files: files.clone(),
                attempt,
            },
            new_offer: None,
            reported: None,
            outcome: None,
        };
        let mut delayed = sending(first);
        files.tasks.finish(&id, &Err(FileError::Paused));
        let (cancel, next) = files.tasks.begin_resume_attempt(&id).unwrap();
        assert!(matches!(
            delayed.next_output().await.unwrap(),
            Output::Complete(None)
        ));
        assert!(matches!(
            &delayed,
            Resource::SendingFile {
                outcome: Some(LocalApiUploadOutcome::Paused { .. }),
                ..
            }
        ));
        drop(delayed);
        assert!(!cancel.is_cancelled());
        drop(sending(next));
        assert!(cancel.is_cancelled());
        drop(files);
        client.close().await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn one_shot_echoes_short_binary_records_before_eof_and_reports_exit() {
        use std::process::Stdio;
        use tokio::io::AsyncReadExt as _;

        // Pipes already have the desired terminal settings. Run the actual
        // wrapper without stty, with stdin still open while waiting for echo.
        let mut child = tokio::process::Command::new("/bin/bash")
            .args([
                "--noprofile",
                "--norc",
                "-c",
                COMMAND_RUNNER
                    .strip_prefix("stty icanon -echo -opost || exit; ")
                    .unwrap(),
                "miocube-cli",
                "nonce",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut output = child.stdout.take().unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut marker = [0; 9];
            output.read_exact(&mut marker).await.unwrap();
            assert_eq!(&marker, b"\x1enonce:R\x1f");
            let command = STANDARD.encode("cat; exit 7");
            input
                .write_all(format!("{command}\n.\n").as_bytes())
                .await
                .unwrap();
            for bytes in [&b"\0"[..], b"\xff\n", &[0x91; 768]] {
                let record = format!("{}\n", STANDARD.encode(bytes));
                input.write_all(record.as_bytes()).await.unwrap();
                let mut echo = vec![0; bytes.len()];
                output.read_exact(&mut echo).await.unwrap();
                assert_eq!(echo, bytes);
            }
            input.write_all(b".\n").await.unwrap();
            output.read_exact(&mut marker).await.unwrap();
            assert_eq!(&marker, b"\x1enonce:7\x1f");
        })
        .await
        .expect("command waited for more stdin");
        child.kill().await.unwrap();
    }

    #[test]
    fn one_shot_filters_split_status_markers_without_dropping_stdout() {
        let mut output = CommandOutput::new("nonce");
        assert_eq!(
            output.push(b"bash startup text\x1eno").unwrap(),
            (b"bash startup text".to_vec(), None)
        );
        assert_eq!(
            output.push(b"nce:R\x1f").unwrap(),
            (vec![], Some(CommandMarker::Ready))
        );
        assert_eq!(
            output.push(b"binary\0data\x1en").unwrap(),
            (b"binary\0data".to_vec(), None)
        );
        assert_eq!(output.push(b"once:").unwrap(), (vec![], None));
        assert_eq!(
            output.push(b"1\x1f").unwrap(),
            (vec![], Some(CommandMarker::Exited(1)))
        );
    }

    #[tokio::test]
    async fn an_interrupted_download_poll_keeps_the_same_disk_job() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = b"contents";
        let source = Staged::from(SpoolFile::create_in(dir.path()).unwrap());
        source.append(Zeroizing::new(bytes.to_vec())).await.unwrap();

        let (locked, lock_acquired) = tokio::sync::oneshot::channel();
        let (unlock, release_lock) = std::sync::mpsc::channel();
        let spool = source.0.clone();
        let blocker = tokio::task::spawn_blocking(move || {
            let _lock = spool.lock().unwrap();
            locked.send(()).unwrap();
            let _ = release_lock.recv();
        });
        lock_acquired.await.unwrap();

        let mut resource = Resource::Download(Download {
            source,
            receipt: FileReceipt {
                id: "task".into(),
                size: bytes.len() as u64,
                sha256: hex::encode(Sha256::digest(bytes)),
                saved_name: "file".into(),
            },
            sent: 0,
            read: None,
            ready: VecDeque::new(),
        });
        let mut ids = Vec::new();
        for _ in 0..2 {
            assert!(
                tokio::time::timeout(Duration::from_millis(50), resource.next_output())
                    .await
                    .is_err()
            );
            let Resource::Download(download) = &resource else {
                unreachable!()
            };
            ids.push(download.read.as_ref().unwrap().id());
        }
        unlock.send(()).unwrap();
        blocker.await.unwrap();
        assert_eq!(ids[0], ids[1]);
        assert!(
            matches!(resource.next_output().await.unwrap(), Output::Bytes(data) if data == bytes)
        );
        assert!(matches!(
            resource.next_output().await.unwrap(),
            Output::Complete(None)
        ));
    }

    #[tokio::test]
    async fn a_write_half_close_and_a_transport_disconnect_are_distinct() {
        let (mut client, mut server) = tokio::io::duplex(128);
        let mut reader = FrameReader::new();
        client.shutdown().await.unwrap();
        assert!(matches!(
            next_input_frame(&mut server, &mut reader, false)
                .await
                .unwrap(),
            InputFrame::Eof
        ));
        assert!(
            tokio::time::timeout(
                Duration::from_millis(20),
                next_input_frame(&mut server, &mut reader, true)
            )
            .await
            .is_err()
        );
        drop(client);
        assert!(matches!(
            next_input_frame(&mut server, &mut reader, true)
                .await
                .unwrap(),
            InputFrame::Disconnected
        ));
    }
}

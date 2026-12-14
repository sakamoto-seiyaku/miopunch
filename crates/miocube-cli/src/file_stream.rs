use std::{
    borrow::Cow,
    fs::{self, File, OpenOptions},
    io::{self, Read, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

#[cfg(unix)]
use std::os::fd::AsRawFd as SourceHandle;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle as SourceHandle;

use miocube_core::file_transfer::{FileOffer, MAX_BASENAME, SendError, verify_upload_source_end};
use miocube_native::local_api::LocalApiFileDigest;
use miocube_types::host_ipc::{
    LOCAL_API_MAX_FILE_BYTES, LocalApiEvent, LocalApiStreamSpec, LocalApiUploadOutcome,
    RecoveryPassphrase, StreamOpenMeta, local_api_file_fits,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite};
use zeroize::Zeroizing;

use crate::{
    output::{CliError, Output, Result, UploadReport, UploadResult},
    transport::{StreamFrame, open_stream},
    tty::read_passphrase_masked,
};

const CHUNK_BYTES: usize = 64 * 1024;
const BATCH_FRAMES: usize = 16;
const BATCH_BYTES: usize = CHUNK_BYTES * BATCH_FRAMES;

// Compare observations of opened handles, never a path stat followed by open.
#[derive(Eq, PartialEq)]
struct Version {
    object: (u64, u64),
    size: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    changed: (i64, i64),
    #[cfg(windows)]
    changed: i64,
}

fn version(file: &impl SourceHandle, meta: &fs::Metadata) -> io::Result<Version> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt as _;
    #[cfg(unix)]
    let object = {
        let _ = file;
        (meta.dev(), meta.ino())
    };
    #[cfg(windows)]
    let (object, changed) = {
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandle,
            GetFileInformationByHandleEx,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        let mut basic = FILE_BASIC_INFO::default();
        // SAFETY: the source handle stays open and info is writable.
        if unsafe {
            GetFileInformationByHandle(file.as_raw_handle(), &mut info) == 0
                || GetFileInformationByHandleEx(
                    file.as_raw_handle(),
                    FileBasicInfo,
                    (&raw mut basic).cast(),
                    size_of::<FILE_BASIC_INFO>() as u32,
                ) == 0
        } {
            return Err(io::Error::last_os_error());
        }
        let index = u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow);
        (
            (u64::from(info.dwVolumeSerialNumber), index),
            basic.ChangeTime,
        )
    };
    Ok(Version {
        object,
        size: meta.len(),
        modified: meta.modified()?,
        #[cfg(unix)]
        changed: (meta.ctime(), meta.ctime_nsec()),
        #[cfg(windows)]
        changed,
    })
}

fn open_regular(path: &Path) -> Result<(File, fs::Metadata)> {
    let context = || format!("read {}", path.display());
    let mut options = OpenOptions::new();
    options.read(true);
    // Inspect the opened handle; opening a swapped-in FIFO must not block.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    #[cfg(windows)]
    if !fs::metadata(path)
        .map_err(|error| CliError::io(error, context()))?
        .is_file()
    {
        return Err(CliError::usage(format!(
            "not a regular file: {}",
            path.display()
        )));
    }
    let file = options
        .open(path)
        .map_err(|error| CliError::io(error, context()))?;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_DISK, GetFileType};

        // SAFETY: the File owns the live handle for this call.
        if unsafe { GetFileType(file.as_raw_handle()) } != FILE_TYPE_DISK {
            return Err(CliError::usage(format!(
                "not a regular file: {}",
                path.display()
            )));
        }
    }
    let metadata = file
        .metadata()
        .map_err(|error| CliError::io(error, context()))?;
    if !metadata.is_file() {
        return Err(CliError::usage(format!(
            "not a regular file: {}",
            path.display()
        )));
    }
    Ok((file, metadata))
}

pub(crate) fn read_secret_file(path: &Path, max_bytes: usize) -> Result<Zeroizing<Vec<u8>>> {
    let (file, metadata) = open_regular(path)?;
    let size = metadata.len();
    if size > max_bytes as u64 {
        return Err(CliError::usage(format!(
            "{} exceeds the {max_bytes}-byte limit",
            path.display()
        )));
    }
    // Reject growth instead of reallocating a buffer containing secret bytes.
    let mut bytes = Zeroizing::new(vec![0; size as usize + 1]);
    let mut used = 0;
    while used < bytes.len() {
        match (&file).read(&mut bytes[used..]) {
            Ok(0) => break,
            Ok(count) => used += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(CliError::io(error, format!("read {}", path.display()))),
        }
    }
    if used != size as usize {
        return Err(CliError::usage(format!(
            "{} changed during read",
            path.display()
        )));
    }
    bytes.truncate(used);
    Ok(bytes)
}

fn safe_name(name: &str) -> bool {
    #[cfg(not(windows))]
    use miocube_core::file_transfer::is_basename as valid;
    #[cfg(windows)]
    use miocube_core::file_transfer::is_windows_component as valid;

    valid(name) && name.encode_utf16().count() <= MAX_BASENAME
}

struct AtomicOutput {
    temp: PathBuf,
    destination: PathBuf,
}

impl AtomicOutput {
    fn create(destination: &Path) -> Result<(Self, File)> {
        Self::create_with(destination, create_staging_file)
    }

    fn create_credential(destination: &Path) -> Result<(Self, File)> {
        #[cfg(windows)]
        let destination = {
            use miocube_native::windows_service::config::reject_machine_state_output;

            let context = || format!("inspect credential destination {}", destination.display());
            let parent = output_parent(destination)
                .canonicalize()
                .map_err(|error| CliError::io(error, context()))?;
            let name = destination
                .file_name()
                .ok_or_else(|| CliError::usage("destination must have a valid file name"))?;
            let destination = parent.join(name);
            reject_machine_state_output(&destination)
                .map_err(|error| CliError::io(error, context()))?;
            destination
        };
        Self::create_with(destination.as_ref(), create_credential_staging_file)
    }

    fn create_with(
        destination: &Path,
        create: impl Fn(&Path) -> io::Result<File>,
    ) -> Result<(Self, File)> {
        static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
        let parent = output_parent(destination);
        if destination
            .file_name()
            .and_then(|name| name.to_str())
            .is_none_or(|name| !safe_name(name))
        {
            return Err(CliError::usage("destination must have a valid file name"));
        }
        match fs::symlink_metadata(destination) {
            Ok(_) => {
                return Err(CliError::failed(format!(
                    "{} already exists",
                    destination.display()
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(CliError::io(
                    error,
                    format!("inspect {}", destination.display()),
                ));
            }
        }
        loop {
            let index = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let temp = parent.join(format!(".miocube-{}-{index}.partial", std::process::id()));
            if temp == destination {
                continue;
            }
            match create(&temp) {
                Ok(file) => {
                    return Ok((
                        Self {
                            temp,
                            destination: destination.to_owned(),
                        },
                        file,
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(CliError::io(
                        error,
                        format!("create file in {}", parent.display()),
                    ));
                }
            }
        }
    }

    fn publish(mut self) -> Result<()> {
        publish_no_replace(&self.temp, &self.destination).map_err(|error| {
            CliError::io(error, format!("publish {}", self.destination.display()))
        })?;
        // On Windows a successful rename consumed the temporary entry.
        if cfg!(windows) {
            self.temp.clear();
        }
        Ok(())
    }
}

impl Drop for AtomicOutput {
    fn drop(&mut self) {
        if !self.temp.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.temp);
        }
    }
}

fn output_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

#[cfg(not(windows))]
fn publish_no_replace(source: &Path, destination: &Path) -> io::Result<()> {
    fs::hard_link(source, destination)
}

#[cfg(windows)]
fn publish_no_replace(source: &Path, destination: &Path) -> io::Result<()> {
    use miocube_native::windows_service::config::win32_wide_path;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};

    let source = win32_wide_path(source)?;
    let destination = win32_wide_path(destination)?;
    // Same-directory rename, without replace or copy fallback. This also
    // works on volumes without hard links (e.g. exFAT).
    if unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn create_staging_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(unix)]
use create_staging_file as create_credential_staging_file;

#[cfg(windows)]
fn create_credential_staging_file(path: &Path) -> io::Result<File> {
    use std::{
        mem::size_of,
        os::windows::io::FromRawHandle as _,
        ptr::{null, null_mut},
    };
    use windows_sys::Win32::{
        Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree},
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_READ_ATTRIBUTES,
            GetVolumeInformationByHandleW,
        },
        System::SystemServices::FILE_PERSISTENT_ACLS,
    };

    let wide = miocube_native::windows_service::config::win32_wide_path(path)?;
    let sid = crate::transport::current_user_sid()?;
    let sddl: Vec<_> = format!("O:{sid}D:P(A;;FA;;;{sid})")
        .encode_utf16()
        .chain([0])
        .collect();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: sddl is NUL-terminated; Windows allocates the returned descriptor.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    // SAFETY: wide is NUL-terminated and the protected descriptor remains live.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_WRITE | FILE_READ_ATTRIBUTES,
            0,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    };
    let error = (handle == INVALID_HANDLE_VALUE).then(io::Error::last_os_error);
    // SAFETY: the conversion API allocated this descriptor with LocalAlloc.
    unsafe { LocalFree(descriptor) };
    if let Some(error) = error {
        return Err(error);
    }

    // SAFETY: CreateFileW returned a new owned handle; transfer ownership once.
    let file = unsafe { File::from_raw_handle(handle) };
    let mut flags = 0;
    // Refuse to write secrets on a filesystem that could ignore the DACL.
    let error = if unsafe {
        GetVolumeInformationByHandleW(
            handle,
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            &mut flags,
            null_mut(),
            0,
        )
    } == 0
    {
        Some(io::Error::last_os_error())
    } else if flags & FILE_PERSISTENT_ACLS == 0 {
        Some(io::Error::new(
            io::ErrorKind::Unsupported,
            "credential export requires a filesystem with persistent ACLs",
        ))
    } else {
        None
    };
    if let Some(error) = error {
        drop(file);
        fs::remove_file(path)?;
        return Err(error);
    }
    Ok(file)
}

#[derive(Clone, Copy)]
pub(crate) enum UploadTarget<'a> {
    Peer(&'a str),
    Task(&'a str),
}

#[derive(Clone, Copy)]
pub(crate) enum Destination<'a> {
    Peer(miocube_types::NodeId),
    Task(&'a str),
}

pub(super) struct Selection<'a> {
    path: &'a Path,
    version: Version,
    pin: Option<File>,
}

impl<'a> Selection<'a> {
    pub(super) fn check(
        path: &'a Path,
        target: UploadTarget<'_>,
        pins: &mut usize,
    ) -> Result<Self> {
        let upload = Upload::open(path, target)?;
        // Some filesystems provide times but no stable file index. Keep the
        // original handle in that case; never compare two unknown identities.
        let pin = if upload.version.object.1 == 0 {
            if *pins >= 8 {
                return Err(CliError::failed(format!(
                    "cannot safely reopen {}; send fewer files at once",
                    path.display()
                )));
            }
            *pins += 1;
            Some(upload.file)
        } else {
            None
        };
        Ok(Self {
            path,
            version: upload.version,
            pin,
        })
    }

    pub(super) fn reopen(self, target: UploadTarget<'_>) -> Result<Upload<'a>> {
        let upload = Upload::from_selection(self.path, target, self.pin)?;
        if upload.version != self.version {
            return Err(CliError::failed(format!(
                "{} changed after selection",
                self.path.display()
            )));
        }
        Ok(upload)
    }
}

pub(crate) struct Upload<'a> {
    name: Cow<'a, str>,
    size: u64,
    file: File,
    version: Version,
}

impl<'a> Upload<'a> {
    pub fn open(path: &'a Path, target: UploadTarget<'_>) -> Result<Self> {
        Self::from_selection(path, target, None)
    }

    fn from_selection(path: &'a Path, target: UploadTarget<'_>, pin: Option<File>) -> Result<Self> {
        let name = match target {
            UploadTarget::Peer(_) => path
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| safe_name(name))
                .map(Cow::Borrowed)
                .ok_or_else(|| CliError::usage(format!("invalid file name: {}", path.display())))?,
            // Only used for local read errors; the original task owns the name.
            UploadTarget::Task(_) => path.to_string_lossy(),
        };
        let (file, metadata) = match pin {
            Some(file) => {
                let metadata = file.metadata()?;
                (file, metadata)
            }
            None => open_regular(path)?,
        };
        let size = metadata.len();
        if !local_api_file_fits(size) {
            return Err(CliError::usage(format!(
                "{} exceeds the {LOCAL_API_MAX_FILE_BYTES}-byte upload limit",
                path.display()
            )));
        }
        let version = version(&file, &metadata)
            .map_err(|error| CliError::io(error, format!("identify {}", path.display())))?;
        Ok(Self {
            name,
            size,
            file,
            version,
        })
    }

    pub async fn send(
        self,
        target: Destination<'_>,
        connection: impl AsyncRead + AsyncWrite + Unpin,
        output: &mut Output<'_>,
        report: &mut UploadReport<'_>,
    ) -> Result<()> {
        let check_source = async |file: &mut tokio::fs::File| {
            verify_upload_source_end(file, async |file| {
                let metadata = file.metadata().await?;
                Ok(version(file, &metadata)? == self.version)
            })
            .await
            .map_err(|error| CliError::io(error, format!("verify {}", self.name)))
        };
        let mut file = tokio::fs::File::from_std(self.file);
        let (spec, declared_digest) = match target {
            Destination::Peer(peer) => {
                let mut digest = LocalApiFileDigest::default();
                let mut remaining = self.size;
                let mut buffer =
                    Zeroizing::new(vec![0; self.size.min(BATCH_BYTES as u64) as usize]);
                while remaining > 0 {
                    let len = remaining.min(buffer.len() as u64) as usize;
                    file.read_exact(&mut buffer[..len])
                        .await
                        .map_err(|error| CliError::io(error, format!("hash {}", self.name)))?;
                    digest.update(&buffer[..len]);
                    remaining -= len as u64;
                }
                check_source(&mut file).await?;
                let sha256_hex = digest.finish();
                if self.size != 0 {
                    file.seek(SeekFrom::Start(0)).await?;
                }
                let spec = LocalApiStreamSpec::FileSend {
                    peer: peer.to_string(),
                    relative_name: self.name.to_string(),
                    total_bytes: self.size,
                    sha256_hex: sha256_hex.clone(),
                };
                (spec, Some(sha256_hex))
            }
            Destination::Task(task_id) => (
                LocalApiStreamSpec::FileResume {
                    task_id: task_id.to_owned(),
                    total_bytes: self.size,
                },
                None,
            ),
        };
        // Opening can immediately start an empty file. Record uncertainty
        // outside the cancellable future before sending the request.
        report.result = UploadResult::Transfer(LocalApiUploadOutcome::Unconfirmed {
            detail: "Upload interrupted. Check file ls before sending again.".into(),
        });
        let (mut reader, mut writer, meta) =
            open_stream(connection, spec, |event| output.event(event))
                .await
                .inspect_err(|error| report.open_error(error))?;
        if !matches!(meta, StreamOpenMeta::Upload) {
            return Err(CliError::failed("daemon did not confirm a file upload"));
        }
        let upload = async {
            let mut remaining = self.size;
            let mut buffer = Zeroizing::new(vec![0; self.size.min(BATCH_BYTES as u64) as usize]);
            while remaining != 0 {
                let length = remaining.min(BATCH_BYTES as u64) as usize;
                file.read_exact(&mut buffer[..length])
                    .await
                    .map_err(|error| CliError::io(error, format!("read {}", self.name)))?;
                if remaining == length as u64 && matches!(target, Destination::Peer(_)) {
                    check_source(&mut file).await?;
                }
                for chunk in buffer[..length].chunks(CHUNK_BYTES) {
                    writer.bytes(chunk).await?;
                }
                remaining -= length as u64;
            }
            Ok::<(), CliError>(())
        };
        let completion = async {
            loop {
                match reader.next().await? {
                    StreamFrame::Event(LocalApiEvent::FileUploadStarted { task_id, .. }) => {
                        if task_id.is_empty()
                            || report.task_id.is_some()
                            || matches!(target, Destination::Task(id) if id != task_id)
                        {
                            return Err(CliError::failed("invalid upload task identity"));
                        }
                        report.task_id = Some(task_id);
                    }
                    StreamFrame::Event(LocalApiEvent::FileUploadOutcome {
                        task_id,
                        outcome,
                        ..
                    }) => {
                        if report.task_id.as_ref() != Some(&task_id) {
                            return Err(CliError::failed("upload task ID does not match"));
                        }
                        if let LocalApiUploadOutcome::Completed { receipt } = &outcome {
                            if let Some(sha256) = declared_digest {
                                let offer = FileOffer {
                                    id: task_id,
                                    name: self.name.to_string(),
                                    size: self.size,
                                    sha256,
                                    selected_destination: false,
                                    tree_entries: None,
                                };
                                SendError::receipt(&offer, receipt.clone()).map_err(|_| {
                                    CliError::failed("save receipt does not match upload")
                                })?;
                            } else if receipt.id != task_id {
                                return Err(CliError::failed("save receipt task ID mismatch"));
                            }
                        }
                        report.result = UploadResult::Transfer(outcome);
                        // Drain the lifecycle close without letting a lost close
                        // erase a result the host has already confirmed.
                        let _ = reader.next().await;
                        return Ok(());
                    }
                    StreamFrame::Event(event) => output.event(&event)?,
                    StreamFrame::Closed { .. } => {
                        return Err(CliError::failed("stream closed without an upload outcome"));
                    }
                    StreamFrame::Data(_) => {
                        return Err(CliError::failed("unexpected data on file upload"));
                    }
                }
            }
        };
        tokio::try_join!(upload, completion)?;
        Ok(())
    }
}

pub(crate) async fn receive(
    connection: impl AsyncRead + AsyncWrite + Send + Unpin,
    task: &miocube_types::host_ipc::FileTaskStatusDto,
    directory: &Path,
    output: &mut Output<'_>,
) -> Result<(PathBuf, u64)> {
    if task.directory || !safe_name(&task.name) {
        return Err(CliError::usage(
            "receive requires a single file with a safe basename",
        ));
    }
    let spec = LocalApiStreamSpec::FileRecv {
        task_id: task.id.clone(),
    };
    let (reader, _writer, meta) =
        open_stream(connection, spec, |event| output.event(event)).await?;
    let receipt = match meta {
        StreamOpenMeta::Download { receipt } if receipt.id == task.id => receipt,
        _ => {
            return Err(CliError::failed(
                "file stream did not return a receipt for the requested task",
            ));
        }
    };
    if !safe_name(&receipt.saved_name) {
        return Err(CliError::failed(
            "file receipt does not contain a safe basename",
        ));
    }

    let destination = directory.join(&receipt.saved_name);
    let (pending, mut file) = AtomicOutput::create(&destination)?;
    let mut batch = Vec::with_capacity(BATCH_FRAMES);
    let mut buffered = 0;
    let mut reader = reader;
    let mut digest = LocalApiFileDigest::default();
    let mut remaining = receipt.size;
    loop {
        match reader.next().await? {
            StreamFrame::Data(frame) => {
                let bytes = frame.payload();
                if bytes.is_empty() || bytes.len() as u64 > remaining {
                    return Err(CliError::failed(
                        "received more data than the receipt declared",
                    ));
                }
                digest.update(bytes);
                remaining -= bytes.len() as u64;
                buffered += bytes.len();
                batch.push(frame);
                if batch.len() == BATCH_FRAMES || buffered >= BATCH_BYTES || remaining == 0 {
                    buffered = 0;
                    // Move the wiping frame owners, not a second contiguous copy.
                    (file, batch) = tokio::task::spawn_blocking(move || {
                        for frame in batch.drain(..) {
                            file.write_all(frame.payload())?;
                        }
                        Ok::<_, io::Error>((file, batch))
                    })
                    .await
                    .map_err(|_| CliError::failed("download writer stopped"))??;
                }
            }
            StreamFrame::Event(_) => {}
            StreamFrame::Closed { .. } if remaining == 0 => break,
            StreamFrame::Closed { .. } => {
                return Err(CliError::failed(format!(
                    "file stream ended with {remaining} bytes missing"
                )));
            }
        }
    }
    if digest.finish() != receipt.sha256 {
        return Err(CliError::failed(
            "received file does not match the receipt SHA-256",
        ));
    }
    tokio::fs::File::from_std(file).sync_all().await?;
    pending.publish()?;
    Ok((destination, receipt.size))
}

pub(crate) async fn passphrase(
    path: Option<&Path>,
    output: &mut Output<'_>,
) -> Result<RecoveryPassphrase> {
    let mut text = read_passphrase_masked(path, output).await?;
    Ok(std::mem::take(&mut *text).into())
}

/// The staging handle must close before AtomicOutput unlinks on cancellation.
pub(crate) struct CredentialOutput {
    file: File,
    pending: AtomicOutput,
}

impl CredentialOutput {
    pub(crate) fn stage(path: &Path) -> Result<Self> {
        let (pending, file) = AtomicOutput::create_credential(path)?;
        Ok(Self { file, pending })
    }

    pub(crate) fn publish(self, bytes: &[u8]) -> Result<()> {
        let Self { mut file, pending } = self;
        let destination = pending.destination.clone();
        let result = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        result.map_err(|error| CliError::io(error, format!("write {}", destination.display())))?;
        pending.publish()?;
        // Windows already uses MOVEFILE_WRITE_THROUGH.
        #[cfg(unix)]
        File::open(output_parent(&destination))
            .and_then(|dir| dir.sync_all())
            .map_err(|error| {
                CliError::io(
                    error,
                    format!("sync directory after publishing {}", destination.display()),
                )
            })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_reads_are_bounded_and_require_a_regular_file() {
        let dir = crate::tests::Scratch::new();
        let path = dir.path().join("credential");
        fs::write(&path, b"secret").unwrap();
        assert_eq!(&*read_secret_file(&path, 6).unwrap(), b"secret");
        assert!(read_secret_file(&path, 5).is_err());
        assert!(read_secret_file(dir.path(), 4096).is_err());
    }

    #[test]
    fn local_output_rejects_traversal_and_publishes_without_overwriting() {
        for name in ["..", ".", "", "../x", "/x", "dir\\x", "name:stream", "x\n"] {
            assert!(!safe_name(name), "{name:?}");
        }
        assert!(safe_name("文件.txt"));
        assert!(!safe_name(&"名".repeat(MAX_BASENAME + 1)));
        for name in ["COM0.txt", "COM1.txt", "NUL.txt", "out. ", "LPT¹.txt"] {
            assert_eq!(safe_name(name), !cfg!(windows), "{name:?}");
        }
        let dir = crate::tests::Scratch::new();
        let path = dir.path().join("received");
        let (pending, mut file) = AtomicOutput::create(&path).unwrap();
        file.write_all(b"new").unwrap();
        drop(file);
        assert!(!path.exists());
        fs::write(&path, b"existing").unwrap();
        assert!(pending.publish().is_err());
        assert_eq!(fs::read(&path).unwrap(), b"existing");
        fs::remove_file(&path).unwrap();
        let (pending, file) = AtomicOutput::create(&path).unwrap();
        drop(file);
        pending.publish().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o077, 0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn long_windows_outputs_rename_without_replacement_and_keep_credential_staging() {
        use std::os::windows::ffi::OsStrExt as _;

        let dir = crate::tests::Scratch::new();
        let parent = dir.path().join("a".repeat(150)).join("b".repeat(150));
        fs::create_dir_all(&parent).unwrap();
        assert!(parent.as_os_str().encode_wide().count() > 260);

        let path = parent.join("download");
        let (pending, mut file) = AtomicOutput::create(&path).unwrap();
        file.write_all(b"download").unwrap();
        file.sync_all().unwrap();
        drop(file);
        let temporary = pending.temp.clone();
        pending.publish().unwrap();
        assert!(!temporary.exists());
        assert_eq!(fs::read(&path).unwrap(), b"download");

        let credential = parent.join("backup.mio");
        let (pending, mut file) = AtomicOutput::create_credential(&credential).unwrap();
        file.write_all(b"backup").unwrap();
        file.sync_all().unwrap();
        drop(file);
        pending.publish().unwrap();
        assert_eq!(fs::read(&credential).unwrap(), b"backup");
    }
}

use std::io;

use miocube_native::local_api::archive;
use miocube_native::local_frame::{
    FrameReader, write_binary_frame_with_timeout, write_json_frame_with_timeout,
};
use miocube_types::host_ipc::{
    ArchiveOperation, LocalApiEnvelope, LocalApiEvent, LocalApiRequest, LocalApiResponse,
    LocalApiSecret, LocalApiServerMessage, LocalApiStreamSpec, RecoveryPassphrase, StreamOpenMeta,
    frame::{BinaryChannelKind, BinaryFrame, FrameFault, FrameKind, WRITE_TIMEOUT},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadHalf, WriteHalf};
use zeroize::Zeroizing;

use crate::{
    cli::Endpoint,
    output::{CliError, Exit, Result},
};

#[cfg(unix)]
pub(crate) type Connection = tokio::net::UnixStream;
#[cfg(windows)]
pub(crate) type Connection = tokio::net::windows::named_pipe::NamedPipeClient;

#[cfg(unix)]
use miocube_native::unix_local_api::UnixSession;

fn connect_error(name: impl std::fmt::Display, error: io::Error) -> CliError {
    let exit = if error.kind() == io::ErrorKind::PermissionDenied {
        Exit::PermissionDenied
    } else {
        Exit::Unavailable
    };
    CliError::new(
        exit,
        format!("cannot connect to LocalAPI at {name}: {error}"),
    )
}

#[cfg(windows)]
type Address = miocube_types::host_ipc::CliPipeTarget;

/// Defer discovery until local argument and file checks have succeeded.
pub(crate) struct Session<'a> {
    endpoint: &'a Endpoint,
    #[cfg(unix)]
    unix: Option<UnixSession>,
    #[cfg(windows)]
    address: Option<Address>,
    #[cfg(windows)]
    connection: Option<Connection>,
}

impl<'a> Session<'a> {
    pub fn new(endpoint: &'a Endpoint) -> Self {
        Self {
            endpoint,
            #[cfg(unix)]
            unix: None,
            #[cfg(windows)]
            address: None,
            #[cfg(windows)]
            connection: None,
        }
    }

    #[cfg(unix)]
    async fn selected(&mut self) -> Result<&mut UnixSession> {
        if self.unix.is_none() {
            let endpoint = self.endpoint;
            if endpoint.pipe.is_some() || endpoint.service_name.is_some() {
                return Err(CliError::usage(
                    "--pipe and --service-name are Windows options",
                ));
            }
            let explicit = endpoint.socket.clone().or_else(|| {
                endpoint
                    .data_dir
                    .as_deref()
                    .map(miocube_types::host_ipc::default_socket_path)
            });
            let session = UnixSession::connect(explicit.as_deref())
                .await
                .map_err(|error| {
                    let name = explicit.as_ref().map_or_else(
                        || "default Unix sockets".to_owned(),
                        |path| path.display().to_string(),
                    );
                    connect_error(name, error)
                })?;
            self.unix = Some(session);
        }
        Ok(self.unix.as_mut().unwrap())
    }

    pub async fn control<T>(
        &mut self,
        exchange: impl AsyncFnOnce(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        #[cfg(unix)]
        {
            self.selected().await?.control(exchange).await
        }
        #[cfg(windows)]
        {
            let mut connection = self.stream().await?;
            let result = exchange(&mut connection).await?;
            self.connection = Some(connection);
            Ok(result)
        }
    }

    #[cfg(unix)]
    pub async fn stream(&mut self) -> Result<Connection> {
        let session = self.selected().await?;
        session
            .stream()
            .await
            .map_err(|error| connect_error(session.path().display(), error))
    }

    #[cfg(windows)]
    pub async fn stream(&mut self) -> Result<Connection> {
        if let Some(connection) = self.connection.take() {
            return Ok(connection);
        }
        if let Some(address) = &self.address {
            return connect_at(address).await;
        }
        let (address, connection) = self.endpoint.select().await?;
        self.address = Some(address);
        Ok(connection)
    }
}

impl Endpoint {
    pub async fn connect(&self) -> Result<Connection> {
        Session::new(self).stream().await
    }
}

#[cfg(windows)]
use windows::connect_at;

#[cfg(windows)]
mod windows {
    use std::{
        fmt::Write as _,
        mem::{MaybeUninit, size_of},
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        path::Path,
        time::Duration,
    };

    use miocube_native::{
        connect_authenticated_service_pipe_with_retry,
        windows_service::scm::try_query_service_process_status,
    };
    use miocube_types::host_ipc::{CliPipeTarget, sanitize_pipe_component};
    use windows_sys::Win32::{
        Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_PIPE_BUSY, HANDLE, INVALID_HANDLE_VALUE},
        Security::{
            EqualSid, GetSidIdentifierAuthority, GetSidSubAuthority, GetSidSubAuthorityCount,
            GetTokenInformation, PSID, TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_WRITE_ATTRIBUTES,
            FILE_WRITE_DATA, OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
        },
        System::{
            Pipes::GetNamedPipeServerProcessId,
            Threading::{OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION},
        },
    };

    use super::*;

    const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

    impl Endpoint {
        pub(super) async fn select(&self) -> Result<(Address, Connection)> {
            if self.socket.is_some() {
                return Err(CliError::usage(
                    "--socket is a Unix option; use --pipe on Windows",
                ));
            }
            let target = if self.pipe.is_none()
                && let Some(dir) = &self.data_dir
            {
                if self.service_name.is_some() {
                    return Err(CliError::usage(
                        "select a standalone --data-dir or a managed --service-name, not both",
                    ));
                }
                let profile = profile_name(dir)?;
                let sid = current_user_sid()
                    .map_err(|error| CliError::io(error, "read Windows user SID"))?;
                let path = CliPipeTarget::profile_path(&sid, &profile).map_err(CliError::usage)?;
                CliPipeTarget::Standalone { path }
            } else {
                CliPipeTarget::resolve(self.pipe.as_deref(), self.service_name.as_deref())
                    .map_err(CliError::usage)?
            };
            let connection = connect_at(&target).await?;
            Ok((target, connection))
        }
    }

    pub(super) async fn connect_at(target: &Address) -> Result<Connection> {
        match target {
            CliPipeTarget::Managed { path, service } => connect_service(path, service).await,
            CliPipeTarget::Standalone { path } => connect_standalone(path).await,
        }
    }

    async fn connect_service(pipe_name: &str, service_name: &str) -> Result<Connection> {
        let status = try_query_service_process_status(service_name)
            .map_err(|error| CliError::new(Exit::Unavailable, error))?;
        let pid = status.service_pid().ok_or_else(|| {
            CliError::new(
                Exit::Unavailable,
                format!("Windows service '{service_name}' is not running"),
            )
        })?;
        connect_authenticated_service_pipe_with_retry(pipe_name, pid, CONNECT_TIMEOUT)
            .await
            .map_err(|error| match error {
                FrameFault::Io(error) => connect_error(pipe_name, error),
                other => ipc_error(other),
            })
    }

    async fn connect_standalone(name: &str) -> Result<Connection> {
        let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
        let wide: Vec<_> = name.encode_utf16().chain([0]).collect();
        let pipe = loop {
            match open_identification_pipe(&wide) {
                Ok(pipe) => break pipe,
                Err(error)
                    if (error.kind() == io::ErrorKind::NotFound
                        || error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32))
                        && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(error) => return Err(connect_error(name, error)),
            }
        };
        verify_current_user_pipe(&pipe).map_err(|error| {
            CliError::new(
                Exit::PermissionDenied,
                format!("cannot authenticate LocalAPI at {name}: {error}"),
            )
        })?;
        Ok(pipe)
    }

    fn open_identification_pipe(name: &[u16]) -> io::Result<Connection> {
        // SAFETY: name is a NUL-terminated local pipe path. Do not request
        // GENERIC_WRITE, which includes FILE_CREATE_PIPE_INSTANCE on pipes.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                FILE_GENERIC_READ | FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: Tokio takes ownership of the overlapped handle, also on error.
        unsafe { Connection::from_raw_handle(handle) }
    }

    fn verify_current_user_pipe(pipe: &Connection) -> io::Result<()> {
        let mut pid = 0;
        // SAFETY: the pipe owns its live handle; the OS initializes pid on success.
        if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: process and token are independently owned handles, closed on drop.
        let process = unsafe { OwnedHandle::from_raw_handle(process) };
        let mut token = std::ptr::null_mut();
        if unsafe { OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let server = token_user(token.as_raw_handle())?;
        let caller = token_user(CURRENT_PROCESS_TOKEN)?;
        // SAFETY: both TOKEN_USER buffers keep their SIDs alive through comparison.
        if unsafe { EqualSid(user_sid(&server), user_sid(&caller)) } == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "standalone pipe server does not belong to the current user",
            ));
        }
        Ok(())
    }

    fn profile_name(path: &Path) -> Result<String> {
        let path =
            std::path::absolute(path).map_err(|error| CliError::io(error, "resolve --data-dir"))?;
        let basename = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.trim().is_empty())
            .ok_or_else(|| CliError::usage("--data-dir needs a valid profile name"))?;
        let basename = sanitize_pipe_component(basename);
        Ok(miocube_types::profile_key::profile_key_for_path(
            &path, &basename, true,
        ))
    }

    #[test]
    fn data_dir_matches_the_hosts_validated_profile_key() {
        // Keep this legacy key in sync with the validate_data_dir fixture in the host.
        assert_eq!(
            profile_name(Path::new(r"c:\USERS\alice\.\unused\..\Work-1")).unwrap(),
            "Work-1-da51904d4141"
        );
    }

    // GetCurrentProcessToken is a pseudo-handle and must not be closed.
    const CURRENT_PROCESS_TOKEN: HANDLE = -4isize as HANDLE;

    fn token_user(token: HANDLE) -> io::Result<Vec<MaybeUninit<usize>>> {
        let mut size = 0;
        // SAFETY: the first call asks for the buffer size. The second uses
        // aligned storage and initializes a TOKEN_USER with an in-buffer SID.
        unsafe {
            if GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut size) != 0
                || io::Error::last_os_error().raw_os_error()
                    != Some(ERROR_INSUFFICIENT_BUFFER as i32)
            {
                return Err(io::Error::last_os_error());
            }
            let mut buffer =
                vec![MaybeUninit::<usize>::uninit(); (size as usize).div_ceil(size_of::<usize>())];
            if GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                size,
                &mut size,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(buffer)
        }
    }

    unsafe fn user_sid(buffer: &[MaybeUninit<usize>]) -> PSID {
        // SAFETY: buffer must come from a successful TokenUser query and remain live.
        unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    pub(crate) fn current_user_sid() -> io::Result<String> {
        let user = token_user(CURRENT_PROCESS_TOKEN)?;
        // SAFETY: the Windows token API returned a valid SID in the live buffer.
        unsafe {
            let sid = user_sid(&user);
            let authority = (*GetSidIdentifierAuthority(sid)).Value;
            let authority = authority
                .into_iter()
                .fold(0u64, |value, byte| (value << 8) | u64::from(byte));
            let mut text = if authority > u64::from(u32::MAX) {
                format!("S-1-0x{authority:012x}")
            } else {
                format!("S-1-{authority}")
            };
            for index in 0..u32::from(*GetSidSubAuthorityCount(sid)) {
                write!(text, "-{}", *GetSidSubAuthority(sid, index)).expect("write to string");
            }
            Ok(text)
        }
    }
}

#[cfg(windows)]
pub(crate) use windows::current_user_sid;

fn ipc_error(error: FrameFault) -> CliError {
    match error {
        FrameFault::Io(error)
            if matches!(
                error.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
            ) =>
        {
            CliError::new(Exit::Unavailable, format!("LocalAPI disconnected: {error}"))
        }
        FrameFault::Io(error) => CliError::io(error, "LocalAPI"),
        FrameFault::UnauthorizedClient(message) => CliError::new(Exit::PermissionDenied, message),
        other => CliError::failed(format!("LocalAPI: {other}")),
    }
}

async fn send_request(
    writer: &mut (impl AsyncWrite + Unpin),
    request_id: u64,
    request: LocalApiRequest,
) -> Result<()> {
    write_json_frame_with_timeout(
        writer,
        &LocalApiEnvelope {
            request_id,
            request,
        },
        WRITE_TIMEOUT,
    )
    .await
    .map_err(ipc_error)
}

fn decode_message(payload: Vec<u8>) -> Result<LocalApiServerMessage> {
    let payload = Zeroizing::new(payload);
    serde_json::from_slice(&payload).map_err(|error| ipc_error(error.into()))
}

fn check_response(response: LocalApiResponse) -> Result<LocalApiResponse> {
    match response {
        LocalApiResponse::Error { code, message } => Err(CliError::remote(code, message)),
        other => Ok(other),
    }
}

fn event_request_id(event: &LocalApiEvent) -> Option<u64> {
    match event {
        LocalApiEvent::PingReply { request_id, .. }
        | LocalApiEvent::ThroughputSample { request_id, .. }
        | LocalApiEvent::ThroughputFinished { request_id, .. }
        | LocalApiEvent::StreamOpened { request_id, .. }
        | LocalApiEvent::Progress { request_id, .. } => Some(*request_id),
        LocalApiEvent::FileUploadStarted { .. }
        | LocalApiEvent::FileUploadOutcome { .. }
        | LocalApiEvent::StreamClosed { .. } => None,
    }
}

pub(crate) async fn call(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    request: LocalApiRequest,
    mut on_event: impl FnMut(&LocalApiEvent) -> Result<()>,
) -> Result<LocalApiResponse> {
    const REQUEST_ID: u64 = 1;
    send_request(stream, REQUEST_ID, request).await?;
    let mut reader = FrameReader::new();
    loop {
        let (kind, payload) = reader.read_raw_frame(stream).await.map_err(ipc_error)?;
        if kind != FrameKind::ControlJson {
            return Err(CliError::failed("expected a LocalAPI control frame"));
        }
        match decode_message(payload)? {
            LocalApiServerMessage::Response {
                request_id: REQUEST_ID,
                result,
            } => {
                return check_response(result);
            }
            LocalApiServerMessage::Response { .. } => {
                return Err(CliError::failed(
                    "LocalAPI response request ID does not match",
                ));
            }
            LocalApiServerMessage::Event { event }
                if event_request_id(&event) == Some(REQUEST_ID) =>
            {
                on_event(&event)?;
            }
            LocalApiServerMessage::Event { .. } => {}
        }
    }
}

pub(crate) async fn download_archive(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    operation: ArchiveOperation,
    passphrase: RecoveryPassphrase,
) -> Result<LocalApiSecret> {
    let request = LocalApiRequest::OpenArchive {
        operation,
        passphrase,
    };
    let LocalApiResponse::ArchiveReady { length } = call(stream, request, |_| Ok(())).await? else {
        return Err(CliError::failed("expected a node archive header"));
    };
    archive::receive(stream, length).await.map_err(ipc_error)
}

pub(crate) async fn upload_archive(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    bytes: &[u8],
    passphrase: RecoveryPassphrase,
) -> Result<LocalApiResponse> {
    check_response(
        archive::upload(stream, bytes, passphrase)
            .await
            .map_err(ipc_error)?,
    )
}

pub(crate) async fn open_stream<S: AsyncRead + AsyncWrite + Unpin>(
    mut connection: S,
    stream: LocalApiStreamSpec,
    on_event: impl FnMut(&LocalApiEvent) -> Result<()>,
) -> Result<(
    StreamReader<ReadHalf<S>>,
    StreamWriter<WriteHalf<S>>,
    StreamOpenMeta,
)> {
    let response = call(
        &mut connection,
        LocalApiRequest::OpenStream { stream },
        on_event,
    )
    .await?;
    let LocalApiResponse::StreamOpened { stream_id, meta } = response else {
        return Err(CliError::failed("daemon did not return a stream ID"));
    };
    let (reader, writer) = tokio::io::split(connection);
    Ok((
        StreamReader {
            reader,
            frames: FrameReader::new(),
            stream_id,
        },
        StreamWriter {
            writer,
            stream_id,
            next_request: 2,
        },
        meta,
    ))
}

pub(crate) struct StreamReader<R> {
    reader: R,
    frames: FrameReader,
    stream_id: u64,
}

pub(crate) type StreamData = miocube_types::host_ipc::frame::BinaryPayload<Zeroizing<Vec<u8>>>;

pub(crate) enum StreamFrame {
    Data(StreamData),
    Event(LocalApiEvent),
    Closed { exit_code: Option<i32> },
}

impl<R: AsyncRead + Unpin> StreamReader<R> {
    // FrameReader retains partially read frames when selected alongside input/resize.
    pub async fn next(&mut self) -> Result<StreamFrame> {
        loop {
            let (kind, payload) = self
                .frames
                .read_raw_frame(&mut self.reader)
                .await
                .map_err(ipc_error)?;
            match kind {
                FrameKind::BinaryPayload => {
                    let payload =
                        BinaryFrame::decode_owned(Zeroizing::new(payload)).map_err(ipc_error)?;
                    if payload.channel != BinaryChannelKind::LocalApiStream {
                        return Err(CliError::failed("unexpected LocalAPI binary channel"));
                    }
                    return Ok(StreamFrame::Data(payload));
                }
                FrameKind::ControlJson => match decode_message(payload)? {
                    LocalApiServerMessage::Response { result, .. } => {
                        if !matches!(check_response(result)?, LocalApiResponse::Ok) {
                            return Err(CliError::failed(
                                "unexpected LocalAPI stream control response",
                            ));
                        }
                    }
                    LocalApiServerMessage::Event {
                        event:
                            LocalApiEvent::StreamClosed {
                                stream_id,
                                error,
                                exit_code,
                            },
                    } => {
                        if stream_id != self.stream_id {
                            return Err(CliError::failed(
                                "LocalAPI closed an unexpected stream ID",
                            ));
                        }
                        return match error {
                            None => Ok(StreamFrame::Closed { exit_code }),
                            Some(code) => {
                                Err(CliError::remote(code, format!("stream closed: {code:?}")))
                            }
                        };
                    }
                    LocalApiServerMessage::Event {
                        event:
                            LocalApiEvent::FileUploadStarted { stream_id, .. }
                            | LocalApiEvent::FileUploadOutcome { stream_id, .. },
                    } if stream_id != self.stream_id => {
                        return Err(CliError::failed("upload event for an unexpected stream ID"));
                    }
                    LocalApiServerMessage::Event { event } => return Ok(StreamFrame::Event(event)),
                },
            }
        }
    }
}

pub(crate) struct StreamWriter<W> {
    writer: W,
    stream_id: u64,
    next_request: u64,
}

impl<W: AsyncWrite + Unpin> StreamWriter<W> {
    pub async fn bytes(&mut self, data: &[u8]) -> Result<()> {
        write_binary_frame_with_timeout(
            &mut self.writer,
            BinaryChannelKind::LocalApiStream,
            data,
            WRITE_TIMEOUT,
        )
        .await
        .map_err(ipc_error)
    }

    pub async fn resize(&mut self, cols: u16, rows: u16) -> Result<()> {
        let stream_id = self.stream_id;
        self.control(LocalApiRequest::StreamResize {
            stream_id,
            cols,
            rows,
        })
        .await
    }

    pub async fn close(&mut self) -> Result<()> {
        let stream_id = self.stream_id;
        self.control(LocalApiRequest::StreamClose { stream_id })
            .await
    }

    async fn control(&mut self, request: LocalApiRequest) -> Result<()> {
        let id = self.next_request;
        self.next_request += 1;
        send_request(&mut self.writer, id, request).await
    }
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsStr, path::Path, time::Duration};

    use clap::Parser;
    use tokio::time::timeout;

    use super::Endpoint;
    use crate::Cli;

    fn endpoint_for(dir: &Path) -> Endpoint {
        Cli::try_parse_from([
            OsStr::new("miocube"),
            OsStr::new("--data-dir"),
            dir.as_os_str(),
            OsStr::new("status"),
        ])
        .unwrap()
        .endpoint
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn data_dir_connects_to_the_localapi_socket_inside_the_profile() {
        let dir = crate::tests::Scratch::new();
        let listener = tokio::net::UnixListener::bind(dir.path().join("localapi.sock")).unwrap();
        let _client = endpoint_for(dir.path()).connect().await.unwrap();
        let _accepted = timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn interrupted_control_drops_partial_frame_but_keeps_the_endpoint() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = crate::tests::Scratch::new();
        let listener = tokio::net::UnixListener::bind(dir.path().join("localapi.sock")).unwrap();
        let mut endpoint = endpoint_for(dir.path());
        endpoint.socket = Some(dir.path().join("absent"));
        assert!(endpoint.connect().await.is_err());
        endpoint.socket = None;
        let mut session = super::Session::new(&endpoint);
        timeout(Duration::from_secs(3), async {
            drop(session.stream().await.unwrap());
            let mut host = listener.accept().await.unwrap().0;
            assert_eq!(host.read(&mut [0]).await.unwrap(), 0);
            let mut host = tokio::select! {
                biased;
                result = session.control(async |connection| {
                    super::call(connection, super::LocalApiRequest::Status, |_| Ok(())).await
                }) => panic!("unexpected completion: {result:?}"),
                host = async {
                    let mut host = listener.accept().await.unwrap().0;
                    miocube_native::local_frame::read_raw_frame(&mut host).await.unwrap();
                    host.write_all(b"MCIP").await.unwrap();
                    tokio::task::yield_now().await;
                    host
                } => host,
            };
            assert_eq!(host.read(&mut [0]).await.unwrap(), 0);
            let _stream = session.stream().await.unwrap();
            let _new_peer = listener.accept().await.unwrap();
        })
        .await
        .unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn data_dir_connects_to_the_standalone_hosts_profile_pipe() {
        use miocube_native::windows_service::scm::StandaloneCliPipe;

        let parent = format!("miocube-cli-test-{}", std::process::id());
        let relative = Path::new(&parent).join("Work-1");
        let host_path = std::env::current_dir().unwrap().join(&relative);
        let key = miocube_types::profile_key::profile_key_for_path(&host_path, "Work-1", true);
        let mut listener = StandaloneCliPipe::bind(Some(&key)).unwrap();
        let _client = endpoint_for(&relative).connect().await.unwrap();
        let _accepted = timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
    }
}

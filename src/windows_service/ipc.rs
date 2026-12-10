//! Versioned length-prefixed local IPC framing, role-enforced control sessions,
//! and Windows hardened Named Pipes.
//!
//! Framing and the server-side connection handler operate over any
//! `tokio::io::AsyncRead + AsyncWrite + Unpin` stream so handshake enforcement,
//! role allowlists, server-owned companion identity, lease revocation on
//! session change, timeouts, and cancel-safe framing are verified cross-platform
//! over `tokio::io::duplex` while running over SDDL-hardened Windows Named Pipes
//! in production.

use std::{io, time::Duration};

use miocube_types::host_ipc::LocalApiAccessTier;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::watch,
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use zeroize::Zeroizing;

use super::leases::{ConnectionLeaseGuard, LeaseKind, LeaseRegistry};
use crate::{
    desktop_input::{Point, Rect},
    desktop_stream_wire::{
        AudioHostState, AudioResetReason, Codec, DisplayTopology, KeyframeReason, StreamSettings,
    },
    native_desktop_input::DesktopInputEndReason,
    path_selection::MemberPathKind,
};

/// 4-byte wire framing magic identifying MioCube local IPC frames.
pub const FRAME_MAGIC: [u8; 4] = *b"MCIP";

/// Current local IPC wire protocol version.
pub const IPC_VERSION: u16 = 1;

/// Additive Conn #1 Welcome field; old clients ignore it, and an old
/// service's Welcome decodes with support disabled.
#[derive(Serialize, Deserialize)]
pub(crate) struct UserCompanionWelcome {
    #[serde(flatten)]
    pub(crate) control: ControlMessage,
    #[serde(default)]
    pub(crate) encrypted_recovery_export: bool,
}

/// Maximum permitted payload length per frame (8 MiB).
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Maximum permitted payload length for the initial pre-authentication `Hello`
/// handshake frame (64 KiB), preventing unauthenticated peers from forcing
/// multi-megabyte buffer reservations before role/session checks.
pub const MAX_HELLO_FRAME_BYTES: usize = 64 * 1024;

/// Facility mask and `FACILITY_WIN32` prefix (`0x8007_0000`) used by Win32
/// `HRESULT_FROM_WIN32` values produced by `windows::core::Error::code()`.
const HRESULT_WIN32_FACILITY_MASK: u32 = 0xFFFF_0000;
const HRESULT_WIN32_FACILITY_PREFIX: u32 = 0x8007_0000;

/// Win32 `ERROR_FILE_NOT_FOUND` (`2`) and `ERROR_PIPE_BUSY` (`231`).
const WIN32_ERROR_FILE_NOT_FOUND: u32 = 2;
const WIN32_ERROR_PIPE_BUSY: u32 = 231;

/// Extracts the underlying Win32 error code from an `HRESULT_FROM_WIN32` value
/// (`0x8007_XXXX`), preserving non-Win32 `HRESULT` values verbatim.
pub(crate) fn decode_win32_error_from_hresult(hr: i32) -> i32 {
    let bits = hr as u32;
    if (bits & HRESULT_WIN32_FACILITY_MASK) == HRESULT_WIN32_FACILITY_PREFIX {
        (bits & 0x0000_FFFF) as i32
    } else {
        hr
    }
}

/// Returns `true` when `raw_os_error` represents a transient Windows Named Pipe
/// connection error (`ERROR_PIPE_BUSY` or `ERROR_FILE_NOT_FOUND`), handling both
/// decoded Win32 error codes (`231`/`2`) and raw `HRESULT_FROM_WIN32` values
/// (`0x8007_00E7`/`0x8007_0002`).
pub(crate) fn is_retryable_named_pipe_connect_code(raw_os_error: Option<i32>) -> bool {
    let Some(code) = raw_os_error else {
        return false;
    };
    let win32 = decode_win32_error_from_hresult(code) as u32;
    win32 == WIN32_ERROR_PIPE_BUSY || win32 == WIN32_ERROR_FILE_NOT_FOUND
}

/// Fixed frame header length: magic (4) + version (2) + kind (1) + reserved (1) + len (4).
pub const FRAME_HEADER_BYTES: usize = 12;

/// Maximum time allowed for a newly accepted IPC client to complete `Hello`.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum time allowed for writing a single IPC frame before treating the peer as stalled.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Non-inherited SDDL restricting the Service <-> Desktop agent pipe exclusively
/// to `NT AUTHORITY\SYSTEM`.
pub const AGENT_PIPE_SDDL: &str = "D:P(A;;GA;;;SY)";

/// Non-inherited SDDL restricting the Service <-> User companion pipe to
/// `NT AUTHORITY\SYSTEM` (`GA`) and local interactive users (`IU`) with exact
/// client-only access mask `0x0012019b` (`FILE_GENERIC_READ | FILE_WRITE_DATA |
/// FILE_WRITE_EA | FILE_WRITE_ATTRIBUTES`), strictly excluding
/// `FILE_CREATE_PIPE_INSTANCE` (`0x00000004`) so interactive users cannot
/// create rogue server instances of the pipe.
pub const USER_COMPANION_PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;0x0012019b;;;IU)";

/// Authenticated local users may connect, but never create a server instance.
/// The connected client's effective Windows token determines its CLI privilege.
pub const CLI_PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;0x0012019b;;;AU)";

/// Exact Win32 access mask granted to `INTERACTIVE` (`IU`) on the companion pipe.
pub const USER_COMPANION_IU_ACCESS_MASK: u32 = 0x0012_019b;

/// Win32 `FILE_CREATE_PIPE_INSTANCE` bit (`0x00000004`) that must remain cleared in `IU` ACEs.
pub const FILE_CREATE_PIPE_INSTANCE_BIT: u32 = 0x0000_0004;

/// Top-level frame payload encoding kind.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameKind {
    ControlJson = 1,
    BinaryPayload = 2,
}

impl TryFrom<u8> for FrameKind {
    type Error = IpcError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::ControlJson),
            2 => Ok(Self::BinaryPayload),
            other => Err(IpcError::UnknownFrameKind(other)),
        }
    }
}

/// Security role of a local IPC Named Pipe endpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PipeRole {
    /// Session N `SYSTEM` Desktop agent (`D:P(A;;GA;;;SY)`).
    Agent,
    /// Active console Session N User companion Control RPC (`D:P(A;;GA;;;SY)(A;;0x0012019b;;;IU)`).
    UserCompanion,
    /// Active console Session N User companion dedicated Viewer Media session
    /// (Conn #2 — zero-HoL media stream proxy; acquires `StreamInputSuspension`
    /// rather than a duplicate `UserCompanion` lease).
    UserViewer,
    /// Active console Session N User companion Collaboration bridge
    /// (Conn #3 — user-context Clipboard, cross-screen FileDrag, and T5-B file I/O;
    /// requires an active matching `UserCompanion` Conn #1).
    UserCollab,
    /// Separate console CLI endpoint; never served by the companion or agent protocol.
    Cli,
    /// Active console User companion dedicated File Data Plane (Conn #4).
    /// Requires a matching active UserCompanion Conn #1.
    UserFileData,
}

impl PipeRole {
    /// Returns the non-inherited SDDL security descriptor string for this role.
    pub const fn sddl(self) -> &'static str {
        match self {
            Self::Agent => AGENT_PIPE_SDDL,
            Self::Cli => CLI_PIPE_SDDL,
            Self::UserCompanion | Self::UserViewer | Self::UserCollab | Self::UserFileData => {
                USER_COMPANION_PIPE_SDDL
            }
        }
    }
}

/// Authorization boundary for LocalAPI requests, after pipe admission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CliPrivilegeTier {
    /// SYSTEM or an enabled Administrators SID: unrestricted, including cross-session operations.
    Admin,
    /// Configured operator on the active physical console: routine local reads and writes only.
    AuthorizedOperator,
    /// Other authenticated local clients: status and diagnostics only.
    ReadOnlyUser,
}

impl From<CliPrivilegeTier> for LocalApiAccessTier {
    fn from(tier: CliPrivilegeTier) -> Self {
        match tier {
            CliPrivilegeTier::Admin => Self::Admin,
            CliPrivilegeTier::AuthorizedOperator => Self::Operator,
            CliPrivilegeTier::ReadOnlyUser => Self::ReadOnly,
        }
    }
}

pub(crate) struct AuthenticatedCompanion {
    pub(crate) sid: String,
    pub(crate) request_privilege:
        Box<dyn Fn(Option<&str>) -> Result<CliPrivilegeTier, IpcError> + Send>,
}

impl AuthenticatedCompanion {
    pub(crate) fn for_duplex(sid: impl Into<String>, tier: CliPrivilegeTier) -> Self {
        Self {
            sid: sid.into(),
            request_privilege: Box::new(move |_| Ok(tier)),
        }
    }
}

/// Classifies kernel-derived token facts. `is_console_logon` requires the token
/// to belong to the local interactive console logon, not just its session ID.
pub fn classify_cli_privilege(
    client_sid: &str,
    has_enabled_admin_sid: bool,
    is_console_logon: bool,
    client_session_id: u32,
    active_console_session: Option<u32>,
    operator_sid: Option<&str>,
) -> CliPrivilegeTier {
    if client_sid == "S-1-5-18" || has_enabled_admin_sid {
        CliPrivilegeTier::Admin
    } else if is_console_logon
        && client_session_id != 0
        && client_session_id != u32::MAX
        && active_console_session == Some(client_session_id)
        && operator_sid.is_some_and(|sid| sid.eq_ignore_ascii_case(client_sid))
    {
        CliPrivilegeTier::AuthorizedOperator
    } else {
        CliPrivilegeTier::ReadOnlyUser
    }
}

/// Typed high-throughput binary data channels carried over [`FrameKind::BinaryPayload`].
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BinaryChannelKind {
    VideoFrame = 1,
    AudioFrame = 2,
    CursorUpdate = 3,
    DesktopInputEvent = 4,
    FileChunk = 5,
    ClipboardChunk = 6,
    /// Raw bytes on a dedicated LocalAPI stream connection.
    LocalApiStream = 7,
}

impl TryFrom<u8> for BinaryChannelKind {
    type Error = IpcError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::VideoFrame),
            2 => Ok(Self::AudioFrame),
            3 => Ok(Self::CursorUpdate),
            4 => Ok(Self::DesktopInputEvent),
            5 => Ok(Self::FileChunk),
            6 => Ok(Self::ClipboardChunk),
            7 => Ok(Self::LocalApiStream),
            other => Err(IpcError::UnknownBinaryChannel(other)),
        }
    }
}

/// Typed binary payload frame (1-byte channel discriminant + raw payload bytes).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BinaryFrame {
    pub channel: BinaryChannelKind,
    pub payload: Vec<u8>,
}

/// Core control-plane handshake, heartbeat, lease, startup recovery, and
/// lifecycle messages carried over local Named Pipe IPC.
///
/// Privileged operations such as `SendSAS(FALSE)` are intentionally excluded
/// from the local IPC surface and invoked exclusively inside the Session 0
/// Host service for authorized remote desktop stream sessions.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlMessage {
    Hello {
        role: PipeRole,
        pid: u32,
        session_id: u32,
        protocol_version: u16,
    },
    Welcome {
        service_name: String,
        service_pid: u32,
        active_console_session: Option<u32>,
        protocol_version: u16,
    },
    Ping {
        seq: u64,
    },
    Pong {
        seq: u64,
    },
    AcquireLease {
        lease: LeaseKind,
    },
    ReleaseLease {
        lease: LeaseKind,
    },
    LeaseAck {
        lease: LeaseKind,
        acquired: bool,
        message: Option<String>,
    },
    StartupRecoveryReport {
        interactive_available: bool,
        display_modes_restored: usize,
        display_error: Option<String>,
        audio_mute_restored: bool,
        audio_error: Option<String>,
    },
    /// Service -> Agent: start a desktop stream session on the active Session N desktop.
    /// Note: `audio_exclude_pid` is intentionally NOT carried here — it travels exclusively
    /// on the ordered `StreamAudioExcludePid` path so a stale `StreamStart` snapshot can never
    /// overwrite a newer companion EOF clear.
    StreamStart {
        stream_id: u64,
        settings: StreamSettings,
        host_mute_enabled: bool,
    },
    /// Service -> Agent: stop an active desktop stream session and release held stream inputs.
    StreamStop {
        stream_id: u64,
    },
    /// Agent -> Service: capture + encoder pipeline opened and ready to stream video.
    StreamReady {
        stream_id: u64,
        codec: Codec,
        encoder_implementation: String,
        width: u32,
        height: u32,
        topology: DisplayTopology,
    },
    /// Agent -> Service: stream open or capture pipeline failed fatally.
    StreamFailed {
        stream_id: u64,
        message: String,
    },
    /// Agent -> Service: encoder/display reconfigured; sticky until an IDR for `reconfigure_epoch` is accepted.
    StreamReconfigured {
        stream_id: u64,
        #[serde(default)]
        reconfigure_epoch: u64,
        codec: Codec,
        encoder_implementation: String,
        width: u32,
        height: u32,
        topology: Option<DisplayTopology>,
    },
    /// Service -> Agent: live viewer stream settings update.
    StreamUpdateSettings {
        stream_id: u64,
        settings: StreamSettings,
    },
    /// Service -> Agent: request an immediate IDR keyframe from the capture/encoder worker.
    StreamRequestKeyframe {
        stream_id: u64,
        reason: KeyframeReason,
    },
    /// Service -> Agent: periodic transport telemetry + backlog reset count for congestion rate control.
    StreamTelemetry {
        stream_id: u64,
        rtt_ms: Option<u64>,
        packet_loss_delta: u64,
        route: Option<MemberPathKind>,
        path_id: Option<u32>,
        backlog_resets: u64,
    },
    /// Agent -> Service: host display topology changed mid-stream.
    StreamDisplaysChanged {
        stream_id: u64,
        topology: DisplayTopology,
    },
    /// Agent -> Service: live host audio capture / auto-mute state changed.
    StreamAudioState {
        stream_id: u64,
        state: AudioHostState,
        host_muted: bool,
    },
    /// Agent -> Service: audio stream epoch reset (e.g. default render device hot-switch).
    StreamAudioReset {
        stream_id: u64,
        reason: AudioResetReason,
    },
    /// Service -> Agent: viewer toggled audio receive enabled/disabled.
    StreamAudioEnabled {
        stream_id: u64,
        enabled: bool,
    },
    /// Service -> Agent: live host auto-mute preference update.
    StreamHostMuteChanged {
        host_mute_enabled: bool,
    },
    /// Service -> Agent: active UserCompanion PID for WASAPI Process Loopback self-echo exclusion.
    StreamAudioExcludePid {
        pid: Option<u32>,
    },
    /// Service -> Agent (P0): immediately release all held keys/buttons for an active stream session,
    /// fencing out any older queued `StreamViewer` events with generation `< input_generation`.
    StreamInputRelease {
        stream_id: u64,
        #[serde(default)]
        input_generation: u64,
    },
    /// Agent -> Service: current interactive desktop snapshot for DesktopInput host adapter.
    DesktopInputSnapshot {
        interactive: bool,
        monitors: Vec<Rect>,
        cursor: Point,
    },
    /// Service -> Agent: enable or disable low-level desktop input capture hooks.
    DesktopInputCapture {
        enabled: bool,
    },
    /// Service -> Agent: route local captured input away to a remote peer.
    DesktopInputRoute {
        generation: u64,
        dragging: bool,
    },
    /// Service -> Agent: prepare local desktop to receive remote DesktopInput.
    DesktopInputReceiveRoute {
        generation: u64,
    },
    /// Service -> Agent: return DesktopInput routing back to local desktop.
    DesktopInputResumeLocal {
        generation: u64,
    },
    /// Service -> Agent: place the host cursor at an absolute virtual-screen coordinate.
    DesktopInputPlace {
        #[serde(default)]
        focus_generation: u64,
        point: Point,
        motion_seq: u64,
    },
    /// Service -> Agent (P0): explicitly release a specific held key or mouse button,
    /// fencing out stale P1 input packets from older focus generations.
    DesktopInputRelease {
        #[serde(default)]
        focus_generation: u64,
        kind: AgentReleaseKind,
    },
    /// Agent -> Service (P0): local desktop ended an active DesktopInput focus generation.
    DesktopInputFocusEnded {
        generation: u64,
        reason: DesktopInputEndReason,
    },
    /// Agent -> Service (P1): asynchronous OS cursor coordinate echo after motion/place.
    DesktopInputCursorEcho {
        point: Point,
        motion_seq: u64,
    },
    /// Agent -> Service (P0): snapshot of currently held local keys/buttons.
    DesktopInputHeldState {
        keys: Vec<(u16, u16)>,
        buttons: Vec<u8>,
        dragging: bool,
    },
    /// Companion -> Service (Conn #3 `PipeRole::UserCollab` only): attach collaboration bridge.
    CollabAttach {
        capabilities: Vec<String>,
    },
    /// Service -> Companion (Conn #3 `PipeRole::UserCollab` only): confirm bridge generation.
    CollabAttached {
        bridge_id: u64,
        session_id: u32,
        capabilities: Vec<String>,
    },
    /// Bidirectional Conn #3 (`PipeRole::UserCollab` only) collaboration control envelope.
    CollabMessage {
        message: super::collab_proto::CollabControl,
    },
    /// Bidirectional Conn #4 file data control. RPC replies echo the
    /// request ID; unsolicited messages omit it.
    FileDataMessage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<u64>,
        message: super::collab_proto::FileDataControl,
    },
    Shutdown {
        reason: Option<String>,
    },
}

/// Specific held DesktopInput key or mouse button released over P0 control.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentReleaseKind {
    Key { page: u16, usage: u16 },
    Button { button: u8 },
}

/// Decoded local IPC frame.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IpcFrame {
    Control(ControlMessage),
    Binary(BinaryFrame),
}

/// Verified kernel-derived identity of a connected local Named Pipe client.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ValidatedPipeClient {
    pub pid: u32,
    pub session_id: u32,
}

/// Errors produced by local IPC framing, timeouts, or Windows client session validation.
#[derive(Debug, Error)]
pub enum IpcError {
    #[error("IPC I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid IPC frame magic: {0:?}")]
    InvalidMagic([u8; 4]),
    #[error("unsupported IPC protocol version: {0} (expected {IPC_VERSION})")]
    UnsupportedVersion(u16),
    #[error("unknown IPC frame kind: {0}")]
    UnknownFrameKind(u8),
    #[error("unknown IPC binary channel kind: {0}")]
    UnknownBinaryChannel(u8),
    #[error("IPC frame payload size {size} exceeds limit {limit}")]
    FrameTooLarge { size: usize, limit: usize },
    #[error("IPC binary frame payload is empty (missing channel tag)")]
    EmptyBinaryFrame,
    #[error("IPC JSON codec error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("IPC client rejected: {0}")]
    UnauthorizedClient(String),
    #[error("{}", super::collab_files::ERR_NO_INTERACTIVE_COMPANION)]
    NoInteractiveCompanion,
    #[error("IPC operation timed out: {0}")]
    Timeout(&'static str),
    #[error("IPC protocol violation: {0}")]
    ProtocolViolation(String),
}

/// Pure-Rust server-side validation of a Named Pipe client's kernel session
/// against the current active console session.
pub fn check_pipe_client_session(
    role: PipeRole,
    client_pid: u32,
    client_session_id: u32,
    active_console_session: Option<u32>,
) -> Result<ValidatedPipeClient, IpcError> {
    if client_pid == 0 {
        return Err(IpcError::UnauthorizedClient(
            "client PID must be non-zero".to_owned(),
        ));
    }
    match role {
        PipeRole::Cli => {
            return Err(IpcError::UnauthorizedClient(
                "Cli requires token-based authorization on its dedicated pipe".to_owned(),
            ));
        }
        PipeRole::UserCompanion
        | PipeRole::UserViewer
        | PipeRole::UserCollab
        | PipeRole::UserFileData => {
            let Some(active) = active_console_session else {
                return Err(IpcError::UnauthorizedClient(format!(
                    "rejecting {role:?} pid={client_pid} session={client_session_id}: no active console session"
                )));
            };
            if client_session_id == 0 || client_session_id != active {
                return Err(IpcError::UnauthorizedClient(format!(
                    "rejecting {role:?} pid={client_pid}: session {client_session_id} does not match active console session {active}"
                )));
            }
        }
        PipeRole::Agent => {
            let Some(active) = active_console_session else {
                return Err(IpcError::UnauthorizedClient(format!(
                    "rejecting Agent pid={client_pid} session={client_session_id}: no active console session"
                )));
            };
            if client_session_id != active {
                return Err(IpcError::UnauthorizedClient(format!(
                    "rejecting Agent pid={client_pid}: session {client_session_id} does not match active console session {active}"
                )));
            }
        }
    }
    Ok(ValidatedPipeClient {
        pid: client_pid,
        session_id: client_session_id,
    })
}

/// Cancel-safe frame reader. Reads never go past the current frame, so secret
/// bytes cannot be left in a shared read-ahead allocation or copied on growth.
///
/// Safe to poll inside `tokio::select!` alongside timers or cancellation tokens:
/// dropping an in-flight read future preserves all already-buffered bytes so
/// subsequent calls continue decoding without stream desynchronization.
pub struct FrameReader {
    header: [u8; FRAME_HEADER_BYTES],
    header_read: usize,
    payload: Zeroizing<Vec<u8>>,
    payload_read: usize,
}

impl std::fmt::Debug for FrameReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameReader")
            .field("header_read", &self.header_read)
            .field("payload_read", &self.payload_read)
            .finish_non_exhaustive()
    }
}

impl Default for FrameReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameReader {
    pub fn new() -> Self {
        Self {
            header: [0; FRAME_HEADER_BYTES],
            header_read: 0,
            payload: Zeroizing::default(),
            payload_read: 0,
        }
    }

    pub(crate) async fn read_zeroizing_frame_with_limit<R>(
        &mut self,
        reader: &mut R,
        max_frame_bytes: usize,
    ) -> Result<(FrameKind, Zeroizing<Vec<u8>>), IpcError>
    where
        R: AsyncRead + Unpin,
    {
        while self.header_read < FRAME_HEADER_BYTES {
            let n = reader.read(&mut self.header[self.header_read..]).await?;
            if n == 0 {
                let detail = if self.header_read == 0 {
                    "IPC stream closed cleanly"
                } else {
                    "IPC stream closed mid-frame"
                };
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, detail).into());
            }
            self.header_read += n;
        }

        let (kind, len) = decode_frame_header(&self.header, max_frame_bytes)?;
        // Allocate before reading payload bytes, never while one is resident.
        if self.payload.len() != len {
            self.payload = Zeroizing::new(vec![0; len]);
        }
        while self.payload_read < len {
            let n = reader.read(&mut self.payload[self.payload_read..]).await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "IPC stream closed mid-frame",
                )
                .into());
            }
            self.payload_read += n;
        }
        self.header_read = 0;
        self.payload_read = 0;
        Ok((kind, std::mem::take(&mut self.payload)))
    }

    /// Reads and validates a single raw frame using an explicit payload byte limit
    /// without losing buffered bytes if cancelled.
    pub async fn read_raw_frame_with_limit<R>(
        &mut self,
        reader: &mut R,
        max_frame_bytes: usize,
    ) -> Result<(FrameKind, Vec<u8>), IpcError>
    where
        R: AsyncRead + Unpin,
    {
        let (kind, mut payload) = self
            .read_zeroizing_frame_with_limit(reader, max_frame_bytes)
            .await?;
        Ok((kind, std::mem::take(&mut *payload)))
    }

    /// Reads and validates a single raw frame without losing buffered bytes if cancelled.
    pub async fn read_raw_frame<R>(
        &mut self,
        reader: &mut R,
    ) -> Result<(FrameKind, Vec<u8>), IpcError>
    where
        R: AsyncRead + Unpin,
    {
        self.read_raw_frame_with_limit(reader, MAX_FRAME_BYTES)
            .await
    }

    /// Reads a typed [`IpcFrame`] enforcing `max_frame_bytes` before reserving
    /// payload capacity.
    pub async fn read_frame_with_limit<R>(
        &mut self,
        reader: &mut R,
        max_frame_bytes: usize,
    ) -> Result<IpcFrame, IpcError>
    where
        R: AsyncRead + Unpin,
    {
        let (kind, payload) = self
            .read_raw_frame_with_limit(reader, max_frame_bytes)
            .await?;
        decode_frame(kind, payload)
    }

    /// Reads a typed [`IpcFrame`] with cancel-safety across `tokio::select!`.
    pub async fn read_frame<R>(&mut self, reader: &mut R) -> Result<IpcFrame, IpcError>
    where
        R: AsyncRead + Unpin,
    {
        self.read_frame_with_limit(reader, MAX_FRAME_BYTES).await
    }

    /// Reads the next frame and asserts it is a [`ControlMessage`].
    pub async fn read_control<R>(&mut self, reader: &mut R) -> Result<ControlMessage, IpcError>
    where
        R: AsyncRead + Unpin,
    {
        match self.read_frame(reader).await? {
            IpcFrame::Control(msg) => Ok(msg),
            IpcFrame::Binary(_) => Err(IpcError::UnknownFrameKind(FrameKind::BinaryPayload as u8)),
        }
    }
}

fn decode_frame(kind: FrameKind, payload: Vec<u8>) -> Result<IpcFrame, IpcError> {
    match kind {
        FrameKind::ControlJson => {
            let payload = Zeroizing::new(payload);
            let msg: ControlMessage = serde_json::from_slice(&payload)?;
            Ok(IpcFrame::Control(msg))
        }
        FrameKind::BinaryPayload => {
            let (&tag, rest) = payload.split_first().ok_or(IpcError::EmptyBinaryFrame)?;
            let channel = BinaryChannelKind::try_from(tag)?;
            Ok(IpcFrame::Binary(BinaryFrame {
                channel,
                payload: rest.to_vec(),
            }))
        }
    }
}

/// Writes a single versioned length-prefixed raw frame and flushes `writer`.
pub async fn write_raw_frame<W>(
    writer: &mut W,
    kind: FrameKind,
    payload: &[u8],
) -> Result<(), IpcError>
where
    W: AsyncWrite + Unpin,
{
    if payload.len() > MAX_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge {
            size: payload.len(),
            limit: MAX_FRAME_BYTES,
        });
    }
    let mut header = [0u8; FRAME_HEADER_BYTES];
    header[0..4].copy_from_slice(&FRAME_MAGIC);
    header[4..6].copy_from_slice(&IPC_VERSION.to_le_bytes());
    header[6] = kind as u8;
    header[7] = 0;
    header[8..12].copy_from_slice(&(payload.len() as u32).to_le_bytes());

    writer.write_all(&header).await?;
    if !payload.is_empty() {
        writer.write_all(payload).await?;
    }
    writer.flush().await?;
    Ok(())
}

/// Reads and validates a single versioned length-prefixed raw frame.
///
/// For loops inside `tokio::select!`, prefer [`FrameReader`] so partial reads
/// are preserved across cancellations.
pub async fn read_raw_frame<R>(reader: &mut R) -> Result<(FrameKind, Vec<u8>), IpcError>
where
    R: AsyncRead + Unpin,
{
    FrameReader::new().read_raw_frame(reader).await
}

fn decode_frame_header(
    header: &[u8; FRAME_HEADER_BYTES],
    max_frame_bytes: usize,
) -> Result<(FrameKind, usize), IpcError> {
    let magic: [u8; 4] = [header[0], header[1], header[2], header[3]];
    if magic != FRAME_MAGIC {
        return Err(IpcError::InvalidMagic(magic));
    }
    let version = u16::from_le_bytes([header[4], header[5]]);
    if version != IPC_VERSION {
        return Err(IpcError::UnsupportedVersion(version));
    }
    let kind = FrameKind::try_from(header[6])?;
    let len = u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;
    let limit = max_frame_bytes.min(MAX_FRAME_BYTES);
    if len > limit {
        return Err(IpcError::FrameTooLarge { size: len, limit });
    }
    Ok((kind, len))
}

/// Writes a typed [`IpcFrame`] to `writer`.
pub async fn write_frame<W>(writer: &mut W, frame: &IpcFrame) -> Result<(), IpcError>
where
    W: AsyncWrite + Unpin,
{
    match frame {
        IpcFrame::Control(msg) => write_control(writer, msg).await,
        IpcFrame::Binary(bin) => {
            let total_len = bin.payload.len().saturating_add(1);
            if total_len > MAX_FRAME_BYTES {
                return Err(IpcError::FrameTooLarge {
                    size: total_len,
                    limit: MAX_FRAME_BYTES,
                });
            }
            let mut header = [0u8; FRAME_HEADER_BYTES + 1];
            header[0..4].copy_from_slice(&FRAME_MAGIC);
            header[4..6].copy_from_slice(&IPC_VERSION.to_le_bytes());
            header[6] = FrameKind::BinaryPayload as u8;
            header[7] = 0;
            header[8..12].copy_from_slice(&(total_len as u32).to_le_bytes());
            header[12] = bin.channel as u8;

            writer.write_all(&header).await?;
            if !bin.payload.is_empty() {
                writer.write_all(&bin.payload).await?;
            }
            writer.flush().await?;
            Ok(())
        }
    }
}

/// Reads a typed [`IpcFrame`] from `reader`.
pub async fn read_frame<R>(reader: &mut R) -> Result<IpcFrame, IpcError>
where
    R: AsyncRead + Unpin,
{
    let (kind, payload) = read_raw_frame(reader).await?;
    decode_frame(kind, payload)
}

/// Convenience helper writing a [`ControlMessage`] as a `ControlJson` frame.
pub async fn write_control<W>(writer: &mut W, msg: &ControlMessage) -> Result<(), IpcError>
where
    W: AsyncWrite + Unpin,
{
    let encoded = encode_json(msg)?;
    write_raw_frame(writer, FrameKind::ControlJson, &encoded).await
}

/// Convenience helper writing any [`IpcFrame`] with a bounded write deadline.
pub async fn write_frame_with_timeout<W>(
    writer: &mut W,
    frame: &IpcFrame,
    timeout: Duration,
) -> Result<(), IpcError>
where
    W: AsyncWrite + Unpin,
{
    tokio::time::timeout(timeout, write_frame(writer, frame))
        .await
        .map_err(|_| IpcError::Timeout("IPC frame write"))?
}

/// Convenience helper writing a [`ControlMessage`] with a bounded write deadline.
pub async fn write_control_with_timeout<W>(
    writer: &mut W,
    msg: &ControlMessage,
    timeout: Duration,
) -> Result<(), IpcError>
where
    W: AsyncWrite + Unpin,
{
    tokio::time::timeout(timeout, write_control(writer, msg))
        .await
        .map_err(|_| IpcError::Timeout("control frame write"))?
}

/// Convenience helper reading the next frame and asserting it is a [`ControlMessage`].
pub async fn read_control<R>(reader: &mut R) -> Result<ControlMessage, IpcError>
where
    R: AsyncRead + Unpin,
{
    match read_frame(reader).await? {
        IpcFrame::Control(msg) => Ok(msg),
        IpcFrame::Binary(_) => Err(IpcError::UnknownFrameKind(FrameKind::BinaryPayload as u8)),
    }
}

/// Writes a serialized JSON payload as a `FrameKind::ControlJson` frame with a deadline.
pub async fn write_json_frame_with_timeout<W, T>(
    writer: &mut W,
    msg: &T,
    timeout: Duration,
) -> Result<(), IpcError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = encode_json(msg)?;
    tokio::time::timeout(
        timeout,
        write_raw_frame(writer, FrameKind::ControlJson, &payload),
    )
    .await
    .map_err(|_| IpcError::Timeout("json control frame write"))?
}

fn encode_json<T: Serialize>(message: &T) -> Result<Zeroizing<Vec<u8>>, IpcError> {
    struct WipingWriter {
        bytes: Zeroizing<Vec<u8>>,
        oversized: Option<usize>,
    }

    impl io::Write for WipingWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let size = self.bytes.len().saturating_add(data.len());
            if size > MAX_FRAME_BYTES {
                self.oversized = Some(size);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "IPC JSON payload exceeds the frame limit",
                ));
            }
            if size > self.bytes.capacity() {
                let capacity = size.max(self.bytes.capacity() * 2).min(MAX_FRAME_BYTES);
                let mut next = Zeroizing::new(Vec::with_capacity(capacity));
                next.extend_from_slice(&self.bytes);
                // Reallocation via Vec::reserve would free already-written
                // portions of a passphrase without wiping them.
                self.bytes = next;
            }
            self.bytes.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut writer = WipingWriter {
        bytes: Zeroizing::new(Vec::with_capacity(128)),
        oversized: None,
    };
    let result = serde_json::to_writer(&mut writer, message);
    if let Some(size) = writer.oversized {
        return Err(IpcError::FrameTooLarge {
            size,
            limit: MAX_FRAME_BYTES,
        });
    }
    result?;
    Ok(writer.bytes)
}

/// Writes a [`BinaryFrame`] with a deadline.
pub async fn write_binary_frame_with_timeout<W>(
    writer: &mut W,
    channel: BinaryChannelKind,
    payload: &[u8],
    timeout: Duration,
) -> Result<(), IpcError>
where
    W: AsyncWrite + Unpin,
{
    let total = 1usize.saturating_add(payload.len());
    if total > MAX_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge {
            size: total,
            limit: MAX_FRAME_BYTES,
        });
    }
    let mut framed = Vec::with_capacity(total);
    framed.push(channel as u8);
    framed.extend_from_slice(payload);
    tokio::time::timeout(
        timeout,
        write_raw_frame(writer, FrameKind::BinaryPayload, &framed),
    )
    .await
    .map_err(|_| IpcError::Timeout("binary frame write"))?
}

/// Performs the hardened server-side `Hello` -> `Welcome` handshake on the
/// User Companion Named Pipe. Dedicated roles must match the kernel-verified
/// PID and console session of the active Conn #1 companion.
///
/// For `PipeRole::UserCompanion`, acquires the single-per-session
/// `LeaseKind::UserCompanion` lease **before** sending `Welcome` so a duplicate
/// companion in the same console session receives `Shutdown` immediately.
///
/// Returns `Ok(Some((role, lease_guard)))` on success or `Ok(None)` when cancelled cleanly.
pub async fn complete_user_server_handshake<S, F>(
    stream: &mut S,
    reader: &mut FrameReader,
    client: ValidatedPipeClient,
    service_name: &str,
    leases: &LeaseRegistry,
    shutdown: &CancellationToken,
    session_cancel: &CancellationToken,
    handshake_timeout: Duration,
    write_timeout: Duration,
    verify_active_session: F,
) -> Result<Option<(PipeRole, ConnectionLeaseGuard)>, IpcError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnMut() -> Option<u32>,
{
    complete_user_server_handshake_with_registration(
        stream,
        reader,
        client,
        service_name,
        leases,
        shutdown,
        session_cancel,
        handshake_timeout,
        write_timeout,
        verify_active_session,
        |_, _| Ok(None),
        |_, _| Ok(()),
    )
    .await
}

pub(crate) async fn complete_user_server_handshake_with_registration<S, F, G, A>(
    stream: &mut S,
    reader: &mut FrameReader,
    client: ValidatedPipeClient,
    service_name: &str,
    leases: &LeaseRegistry,
    shutdown: &CancellationToken,
    session_cancel: &CancellationToken,
    handshake_timeout: Duration,
    write_timeout: Duration,
    mut verify_active_session: F,
    mut authenticate: A,
    mut register: G,
) -> Result<Option<(PipeRole, ConnectionLeaseGuard)>, IpcError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnMut() -> Option<u32>,
    A: FnMut(&S, PipeRole) -> Result<Option<String>, IpcError>,
    G: FnMut(PipeRole, Option<String>) -> Result<(), IpcError>,
{
    let first_frame = tokio::select! {
        _ = shutdown.cancelled() => return Ok(None),
        _ = session_cancel.cancelled() => return Ok(None),
        res = tokio::time::timeout(
            handshake_timeout,
            reader.read_frame_with_limit(stream, MAX_HELLO_FRAME_BYTES),
        ) => {
            match res {
                Ok(Ok(frame)) => frame,
                Ok(Err(err)) => return Err(err),
                Err(_) => return Err(IpcError::Timeout("initial User Pipe Hello handshake")),
            }
        }
    };

    let role = match first_frame {
        IpcFrame::Control(ControlMessage::Hello {
            role,
            protocol_version,
            ..
        }) => {
            if !matches!(
                role,
                PipeRole::UserCompanion
                    | PipeRole::UserViewer
                    | PipeRole::UserCollab
                    | PipeRole::UserFileData
            ) {
                let reason = format!(
                    "Hello role mismatch on user pipe: expected UserCompanion, UserViewer, UserCollab, or UserFileData, got {role:?}"
                );
                let _ = write_control_with_timeout(
                    stream,
                    &ControlMessage::Shutdown {
                        reason: Some(reason.clone()),
                    },
                    write_timeout,
                )
                .await;
                return Err(IpcError::ProtocolViolation(reason));
            }
            if protocol_version != IPC_VERSION {
                let _ = write_control_with_timeout(
                    stream,
                    &ControlMessage::Shutdown {
                        reason: Some(format!("unsupported protocol version {protocol_version}")),
                    },
                    write_timeout,
                )
                .await;
                return Err(IpcError::UnsupportedVersion(protocol_version));
            }
            role
        }
        other => {
            let reason = format!("expected Hello as first frame, got {other:?}");
            let _ = write_control_with_timeout(
                stream,
                &ControlMessage::Shutdown {
                    reason: Some(reason.clone()),
                },
                write_timeout,
            )
            .await;
            return Err(IpcError::ProtocolViolation(reason));
        }
    };

    if shutdown.is_cancelled() || session_cancel.is_cancelled() {
        return Ok(None);
    }
    let live_session = verify_active_session();
    check_pipe_client_session(role, client.pid, client.session_id, live_session)?;

    let sid = match authenticate(stream, role) {
        Ok(sid) => sid,
        Err(error) => {
            let _ = write_control_with_timeout(
                stream,
                &ControlMessage::Shutdown {
                    reason: Some(error.to_string()),
                },
                write_timeout,
            )
            .await;
            return Err(error);
        }
    };
    let lease_guard = ConnectionLeaseGuard::allocate(leases.clone());
    if role == PipeRole::UserCompanion {
        let companion_lease = LeaseKind::UserCompanion {
            pid: client.pid,
            session_id: client.session_id,
        };
        if let Err(err) = lease_guard.try_acquire(companion_lease) {
            let reason = match err {
                super::leases::LeaseAcquireError::CompanionAlreadyRegistered { .. } => {
                    "another MioCube companion UI is already attached in this session".to_owned()
                }
                other => format!("{other:?}"),
            };
            let _ = write_control_with_timeout(
                stream,
                &ControlMessage::Shutdown {
                    reason: Some(reason.clone()),
                },
                write_timeout,
            )
            .await;
            return Err(IpcError::UnauthorizedClient(reason));
        }
    } else if matches!(
        role,
        PipeRole::UserViewer | PipeRole::UserCollab | PipeRole::UserFileData
    ) {
        match leases.active_user_companion() {
            Some((owner_pid, owner_session))
                if owner_pid == client.pid && owner_session == client.session_id => {}
            Some((owner_pid, owner_session)) => {
                let reason = format!(
                    "{role:?} (pid={} session={}) does not match active UserCompanion (pid={} session={})",
                    client.pid, client.session_id, owner_pid, owner_session
                );
                let _ = write_control_with_timeout(
                    stream,
                    &ControlMessage::Shutdown {
                        reason: Some(reason.clone()),
                    },
                    write_timeout,
                )
                .await;
                return Err(IpcError::UnauthorizedClient(reason));
            }
            None => {
                let reason = format!("{role:?} requires an active UserCompanion Conn #1 session");
                let _ = write_control_with_timeout(
                    stream,
                    &ControlMessage::Shutdown {
                        reason: Some(reason.clone()),
                    },
                    write_timeout,
                )
                .await;
                return Err(IpcError::UnauthorizedClient(reason));
            }
        }
    }

    if let Err(err) = register(role, sid) {
        let _ = write_control_with_timeout(
            stream,
            &ControlMessage::Shutdown {
                reason: Some(err.to_string()),
            },
            write_timeout,
        )
        .await;
        return Err(err);
    }

    let welcome = ControlMessage::Welcome {
        service_name: service_name.to_owned(),
        service_pid: std::process::id(),
        active_console_session: live_session,
        protocol_version: IPC_VERSION,
    };
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => return Ok(None),
        _ = session_cancel.cancelled() => return Ok(None),
        res = async {
            if role == PipeRole::UserCompanion {
                write_json_frame_with_timeout(
                    stream,
                    &UserCompanionWelcome {
                        control: welcome,
                        encrypted_recovery_export: true,
                    },
                    write_timeout,
                )
                .await
            } else {
                write_control_with_timeout(stream, &welcome, write_timeout).await
            }
        } => res?,
    }
    Ok(Some((role, lease_guard)))
}

/// Configuration for [`serve_ipc_connection`].
pub struct ConnectionServeConfig {
    pub role: PipeRole,
    pub client: ValidatedPipeClient,
    pub service_name: String,
    pub leases: LeaseRegistry,
    pub active_session_rx: watch::Receiver<Option<u32>>,
    pub shutdown: CancellationToken,
    pub session_cancel: CancellationToken,
    pub handshake_timeout: Duration,
    pub write_timeout: Duration,
}

/// Performs the hardened server-side `Hello` -> `Welcome` handshake for an
/// accepted `PipeRole::Agent` connection, returning `Ok(true)` when the
/// handshake completed or `Ok(false)` when cancelled cleanly before completion.
pub async fn complete_agent_server_handshake<S, F>(
    stream: &mut S,
    reader: &mut FrameReader,
    client: ValidatedPipeClient,
    service_name: &str,
    shutdown: &CancellationToken,
    handshake_timeout: Duration,
    write_timeout: Duration,
    mut verify_active_session: F,
) -> Result<bool, IpcError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnMut() -> Option<u32>,
{
    let first_frame = tokio::select! {
        _ = shutdown.cancelled() => return Ok(false),
        res = tokio::time::timeout(
            handshake_timeout,
            reader.read_frame_with_limit(stream, MAX_HELLO_FRAME_BYTES),
        ) => {
            match res {
                Ok(Ok(frame)) => frame,
                Ok(Err(err)) => return Err(err),
                Err(_) => return Err(IpcError::Timeout("initial Agent Hello handshake")),
            }
        }
    };

    match first_frame {
        IpcFrame::Control(ControlMessage::Hello {
            role,
            protocol_version,
            ..
        }) => {
            if role != PipeRole::Agent {
                let reason = format!(
                    "Hello role mismatch: expected {:?}, got {:?}",
                    PipeRole::Agent,
                    role
                );
                let _ = write_control_with_timeout(
                    stream,
                    &ControlMessage::Shutdown {
                        reason: Some(reason.clone()),
                    },
                    write_timeout,
                )
                .await;
                return Err(IpcError::ProtocolViolation(reason));
            }
            if protocol_version != IPC_VERSION {
                let _ = write_control_with_timeout(
                    stream,
                    &ControlMessage::Shutdown {
                        reason: Some(format!("unsupported protocol version {protocol_version}")),
                    },
                    write_timeout,
                )
                .await;
                return Err(IpcError::UnsupportedVersion(protocol_version));
            }
        }
        other => {
            let reason = format!("expected Hello as first frame, got {other:?}");
            let _ = write_control_with_timeout(
                stream,
                &ControlMessage::Shutdown {
                    reason: Some(reason.clone()),
                },
                write_timeout,
            )
            .await;
            return Err(IpcError::ProtocolViolation(reason));
        }
    }

    if shutdown.is_cancelled() {
        return Ok(false);
    }
    let live_session = verify_active_session();
    check_pipe_client_session(PipeRole::Agent, client.pid, client.session_id, live_session)?;

    let welcome = ControlMessage::Welcome {
        service_name: service_name.to_owned(),
        service_pid: std::process::id(),
        active_console_session: live_session,
        protocol_version: IPC_VERSION,
    };
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => return Ok(false),
        res = write_control_with_timeout(stream, &welcome, write_timeout) => {
            res?;
        }
    }
    Ok(true)
}

/// Runs the server-side hardened control loop for one validated IPC connection.
///
/// Security invariants enforced on every connection:
/// 1. The very first frame MUST be [`ControlMessage::Hello`] matching `role`
///    and [`IPC_VERSION`], arriving within `handshake_timeout`.
/// 2. `LeaseKind::UserCompanion { pid, session_id }` is registered strictly by
///    the server using kernel-derived `client.pid` and `client.session_id` only
///    after handshake succeeds; client-supplied `UserCompanion` lease requests
///    are always rejected.
/// 3. Role-based command allowlist:
///    - `UserCompanion`: `Ping`, `AcquireLease(StreamInputSuspension)`,
///      `ReleaseLease(StreamInputSuspension)`, `Shutdown`.
///    - `Agent`: `Ping`, `StartupRecoveryReport`, `Shutdown`.
/// 4. Before executing any privileged command (`AcquireLease` / `ReleaseLease`),
///    the server re-verifies that `client.session_id` still matches the live
///    active console session via `verify_active_session`.
/// 5. Cancelling either `shutdown` or `session_cancel` terminates the loop
///    immediately and drops [`ConnectionLeaseGuard`], atomically releasing all
///    leases held by this connection.
pub async fn serve_ipc_connection<S, F>(
    mut stream: S,
    cfg: ConnectionServeConfig,
    mut verify_active_session: F,
) -> Result<(), IpcError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnMut() -> Option<u32>,
{
    if cfg.role == PipeRole::UserFileData {
        return Err(IpcError::ProtocolViolation(
            "UserFileData requires the dedicated companion connection dispatcher".to_owned(),
        ));
    }

    let mut reader = FrameReader::new();
    let guard = ConnectionLeaseGuard::allocate(cfg.leases);

    // Phase 1: Mandatory Hello handshake within deadline.
    let first_frame = tokio::select! {
        _ = cfg.shutdown.cancelled() => return Ok(()),
        _ = cfg.session_cancel.cancelled() => return Ok(()),
        res = tokio::time::timeout(
            cfg.handshake_timeout,
            reader.read_frame_with_limit(&mut stream, MAX_HELLO_FRAME_BYTES),
        ) => {
            match res {
                Ok(Ok(frame)) => frame,
                Ok(Err(err)) => return Err(err),
                Err(_) => return Err(IpcError::Timeout("initial Hello handshake")),
            }
        }
    };

    match first_frame {
        IpcFrame::Control(ControlMessage::Hello {
            role,
            protocol_version,
            ..
        }) => {
            if role != cfg.role {
                let reason = format!(
                    "Hello role mismatch: expected {:?}, got {:?}",
                    cfg.role, role
                );
                let _ = write_control_with_timeout(
                    &mut stream,
                    &ControlMessage::Shutdown {
                        reason: Some(reason.clone()),
                    },
                    cfg.write_timeout,
                )
                .await;
                return Err(IpcError::ProtocolViolation(reason));
            }
            if protocol_version != IPC_VERSION {
                let _ = write_control_with_timeout(
                    &mut stream,
                    &ControlMessage::Shutdown {
                        reason: Some(format!("unsupported protocol version {protocol_version}")),
                    },
                    cfg.write_timeout,
                )
                .await;
                return Err(IpcError::UnsupportedVersion(protocol_version));
            }
        }
        other => {
            let reason = format!("expected Hello as first frame, got {other:?}");
            let _ = write_control_with_timeout(
                &mut stream,
                &ControlMessage::Shutdown {
                    reason: Some(reason.clone()),
                },
                cfg.write_timeout,
            )
            .await;
            return Err(IpcError::ProtocolViolation(reason));
        }
    }

    // Re-check live active console session (never fall back to stale cached state when
    // no active console session exists) and ensure this connection was not already revoked.
    if cfg.shutdown.is_cancelled() || cfg.session_cancel.is_cancelled() {
        return Err(IpcError::UnauthorizedClient(
            "IPC connection revoked before handshake completion".to_owned(),
        ));
    }
    let live_session = verify_active_session();
    check_pipe_client_session(
        cfg.role,
        cfg.client.pid,
        cfg.client.session_id,
        live_session,
    )?;

    // Register server-owned UserCompanion lease using kernel-derived identity ONLY.
    // Enforce single authoritative UserCompanion per console session so a second
    // process cannot hijack the audio-exclude PID or suspension authority.
    if cfg.role == PipeRole::UserCompanion {
        if let Err(err) = guard.try_acquire(LeaseKind::UserCompanion {
            pid: cfg.client.pid,
            session_id: cfg.client.session_id,
        }) {
            let reason = err.description().to_owned();
            let _ = write_control_with_timeout(
                &mut stream,
                &ControlMessage::Shutdown {
                    reason: Some(reason.clone()),
                },
                cfg.write_timeout,
            )
            .await;
            return Err(IpcError::UnauthorizedClient(reason));
        }
    }

    let welcome = ControlMessage::Welcome {
        service_name: cfg.service_name.clone(),
        service_pid: std::process::id(),
        active_console_session: live_session,
        protocol_version: IPC_VERSION,
    };
    tokio::select! {
        biased;
        _ = cfg.shutdown.cancelled() => {
            drop(guard);
            return Ok(());
        }
        _ = cfg.session_cancel.cancelled() => {
            drop(guard);
            return Ok(());
        }
        res = write_control_with_timeout(&mut stream, &welcome, cfg.write_timeout) => {
            res?;
        }
    }

    // Phase 2: Post-handshake role-enforced command loop.
    const REVOCATION_SHUTDOWN_WRITE_TIMEOUT: Duration = Duration::from_millis(250);
    loop {
        let frame = tokio::select! {
            biased;
            _ = cfg.shutdown.cancelled() => {
                // Release all leases BEFORE any best-effort peer notification write.
                drop(guard);
                let _ = write_control_with_timeout(
                    &mut stream,
                    &ControlMessage::Shutdown {
                        reason: Some("service_stopping".to_owned()),
                    },
                    REVOCATION_SHUTDOWN_WRITE_TIMEOUT,
                )
                .await;
                return Ok(());
            }
            _ = cfg.session_cancel.cancelled() => {
                // Release all leases IMMEDIATELY on session revocation.
                drop(guard);
                let _ = write_control_with_timeout(
                    &mut stream,
                    &ControlMessage::Shutdown {
                        reason: Some("console_session_revoked".to_owned()),
                    },
                    REVOCATION_SHUTDOWN_WRITE_TIMEOUT,
                )
                .await;
                return Ok(());
            }
            res = reader.read_frame(&mut stream) => match res {
                Ok(frame) => frame,
                Err(err) => return Err(err),
            }
        };

        let IpcFrame::Control(msg) = frame else {
            continue;
        };

        let response = match (cfg.role, msg) {
            (_, ControlMessage::Ping { seq }) => Some(ControlMessage::Pong { seq }),
            (_, ControlMessage::Shutdown { .. }) => break,
            (PipeRole::UserCompanion, ControlMessage::AcquireLease { lease }) => {
                let current_active = verify_active_session();
                if check_pipe_client_session(
                    cfg.role,
                    cfg.client.pid,
                    cfg.client.session_id,
                    current_active,
                )
                .is_err()
                {
                    let _ = write_control_with_timeout(
                        &mut stream,
                        &ControlMessage::Shutdown {
                            reason: Some("console_session_no_longer_active".to_owned()),
                        },
                        cfg.write_timeout,
                    )
                    .await;
                    return Err(IpcError::UnauthorizedClient(
                        "UserCompanion session is no longer the active console session".to_owned(),
                    ));
                }
                match lease {
                    LeaseKind::StreamInputSuspension { .. } => {
                        match guard.try_acquire(lease.clone()) {
                            Ok(()) => Some(ControlMessage::LeaseAck {
                                lease,
                                acquired: true,
                                message: None,
                            }),
                            Err(err) => Some(ControlMessage::LeaseAck {
                                lease,
                                acquired: false,
                                message: Some(err.description().to_owned()),
                            }),
                        }
                    }
                    LeaseKind::UserCompanion { .. } => Some(ControlMessage::LeaseAck {
                        lease,
                        acquired: false,
                        message: Some(
                            "UserCompanion identity lease is server-owned and cannot be acquired by clients"
                                .to_owned(),
                        ),
                    }),
                    LeaseKind::UserFileData { .. } | LeaseKind::LocalApiStream { .. } => {
                        Some(ControlMessage::LeaseAck {
                            lease,
                            acquired: false,
                            message: Some("lease is owned by a dedicated connection".to_owned()),
                        })
                    }
                }
            }
            (PipeRole::UserCompanion, ControlMessage::ReleaseLease { lease }) => {
                let current_active = verify_active_session();
                if check_pipe_client_session(
                    cfg.role,
                    cfg.client.pid,
                    cfg.client.session_id,
                    current_active,
                )
                .is_err()
                {
                    let _ = write_control_with_timeout(
                        &mut stream,
                        &ControlMessage::Shutdown {
                            reason: Some("console_session_no_longer_active".to_owned()),
                        },
                        cfg.write_timeout,
                    )
                    .await;
                    return Err(IpcError::UnauthorizedClient(
                        "UserCompanion session is no longer the active console session".to_owned(),
                    ));
                }
                match lease {
                    LeaseKind::StreamInputSuspension { .. } => {
                        let released = guard.release(&lease);
                        Some(ControlMessage::LeaseAck {
                            lease,
                            acquired: false,
                            message: (!released).then(|| "lease not held by connection".to_owned()),
                        })
                    }
                    LeaseKind::UserCompanion { .. } => Some(ControlMessage::LeaseAck {
                        lease,
                        acquired: false,
                        message: Some(
                            "UserCompanion identity lease is server-owned and cannot be released by clients"
                                .to_owned(),
                        ),
                    }),
                    LeaseKind::UserFileData { .. } | LeaseKind::LocalApiStream { .. } => {
                        Some(ControlMessage::LeaseAck {
                            lease,
                            acquired: false,
                            message: Some("lease is owned by a dedicated connection".to_owned()),
                        })
                    }
                }
            }
            (
                PipeRole::Agent,
                ControlMessage::StartupRecoveryReport {
                    interactive_available,
                    display_modes_restored,
                    display_error,
                    audio_mute_restored,
                    audio_error,
                },
            ) => {
                info!(
                    pid = cfg.client.pid,
                    session_id = cfg.client.session_id,
                    interactive_available,
                    display_modes_restored,
                    ?display_error,
                    audio_mute_restored,
                    ?audio_error,
                    "received Session N Desktop agent startup recovery report"
                );
                None
            }
            (role, unexpected) => {
                let reason = format!(
                    "command not permitted for role {role:?} after handshake: {unexpected:?}"
                );
                warn!(
                    ?role,
                    pid = cfg.client.pid,
                    session_id = cfg.client.session_id,
                    %reason,
                    "closing IPC connection on disallowed command"
                );
                let _ = write_control_with_timeout(
                    &mut stream,
                    &ControlMessage::Shutdown {
                        reason: Some(reason.clone()),
                    },
                    cfg.write_timeout,
                )
                .await;
                return Err(IpcError::ProtocolViolation(reason));
            }
        };

        if let Some(reply) = response {
            tokio::select! {
                biased;
                _ = cfg.shutdown.cancelled() => {
                    drop(guard);
                    return Ok(());
                }
                _ = cfg.session_cancel.cancelled() => {
                    drop(guard);
                    return Ok(());
                }
                res = write_control_with_timeout(&mut stream, &reply, cfg.write_timeout) => {
                    res?;
                }
            }
        }
    }
    Ok(())
    // `guard` drops here on every remaining exit path, atomically releasing all leases.
}

#[cfg(windows)]
mod win_pipe {
    use std::{
        ffi::c_void,
        io,
        os::windows::io::{
            AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle, RawHandle,
        },
        time::{Duration, Instant},
    };

    use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer};
    use windows::{
        Win32::{
            Foundation::{ERROR_INSUFFICIENT_BUFFER, HANDLE, HLOCAL, LUID, LocalFree},
            Security::{
                Authorization::{
                    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                    SDDL_REVISION_1,
                },
                CheckTokenMembership, CreateWellKnownSid, GetTokenInformation,
                PSECURITY_DESCRIPTOR, PSID, RevertToSelf, SECURITY_ATTRIBUTES,
                SECURITY_MAX_SID_SIZE, TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TOKEN_STATISTICS,
                TOKEN_USER, TokenSessionId, TokenStatistics, TokenUser, WELL_KNOWN_SID_TYPE,
                WinBuiltinAdministratorsSid, WinInteractiveSid, WinRemoteLogonIdSid,
            },
            Storage::FileSystem::{
                CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
                FILE_FLAGS_AND_ATTRIBUTES, FILE_GENERIC_READ, FILE_SHARE_MODE,
                FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
                SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
            },
            System::{
                Pipes::{
                    CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeClientSessionId,
                    GetNamedPipeServerProcessId, ImpersonateNamedPipeClient, PIPE_READMODE_BYTE,
                    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
                    PIPE_WAIT,
                },
                RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken},
                Threading::{GetCurrentThread, OpenThreadToken},
            },
        },
        core::{BOOL, PCWSTR, PWSTR},
    };

    use super::{
        AuthenticatedCompanion, CliPrivilegeTier, IpcError, PipeRole, ValidatedPipeClient,
        check_pipe_client_session, classify_cli_privilege,
    };
    use crate::windows_service::supervisor::normalize_console_session;

    const PIPE_BUFFER_BYTES: u32 = 64 * 1024;
    const CONNECT_RETRY_DELAY: Duration = Duration::from_millis(50);

    fn encode_wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(Some(0)).collect()
    }

    fn win32_io_error(err: windows::core::Error) -> io::Error {
        io::Error::from_raw_os_error(super::decode_win32_error_from_hresult(err.code().0))
    }

    /// Creates a hardened overlapped Windows Named Pipe server instance with:
    /// - `PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS`
    /// - `PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED` (plus `FILE_FLAG_FIRST_PIPE_INSTANCE` when `first_instance`)
    /// - Explicit non-inherited SDDL from [`PipeRole::sddl`]
    ///
    /// Wrapped into Tokio's [`NamedPipeServer`] for async I/O.
    pub fn create_hardened_named_pipe_server(
        pipe_name: &str,
        role: PipeRole,
        first_instance: bool,
    ) -> io::Result<NamedPipeServer> {
        let wide_name = encode_wide(pipe_name);
        let wide_sddl = encode_wide(role.sddl());

        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `wide_sddl` is a NUL-terminated UTF-16 string; on success Windows
        // allocates `descriptor` with LocalAlloc and we always release it with LocalFree below.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wide_sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
            .map_err(win32_io_error)?;
        }

        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };

        let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first_instance {
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        } else {
            open_mode |= FILE_FLAGS_AND_ATTRIBUTES(0);
        }
        let pipe_mode =
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;

        // SAFETY: `wide_name` and `attributes` (referencing `descriptor`) stay valid for the
        // duration of `CreateNamedPipeW`. The kernel copies the security descriptor before returning.
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(wide_name.as_ptr()),
                open_mode,
                pipe_mode,
                PIPE_UNLIMITED_INSTANCES,
                PIPE_BUFFER_BYTES,
                PIPE_BUFFER_BYTES,
                0,
                Some(&attributes),
            )
        };
        let last_err = if handle.is_invalid() {
            Some(io::Error::last_os_error())
        } else {
            None
        };

        // SAFETY: `descriptor.0` was allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        }

        if let Some(err) = last_err {
            return Err(err);
        }

        // SAFETY: `handle` is a valid, freshly created overlapped Named Pipe server handle.
        // `NamedPipeServer::from_raw_handle` immediately wraps `handle` inside Mio's owned
        // `NamedPipe` before fallible I/O registration, so on `Err` Mio closes the handle;
        // we must NOT manually call `CloseHandle` on `Err`.
        unsafe { NamedPipeServer::from_raw_handle(handle.0 as RawHandle) }
    }

    fn pipe_client(raw_handle: RawHandle) -> io::Result<ValidatedPipeClient> {
        let handle = HANDLE(raw_handle);
        let mut pid = 0u32;
        let mut session_id = 0u32;
        // SAFETY: handle is an open connected server pipe, and both outputs are writable.
        unsafe {
            GetNamedPipeClientProcessId(handle, &mut pid).map_err(win32_io_error)?;
            GetNamedPipeClientSessionId(handle, &mut session_id).map_err(win32_io_error)?;
        }
        Ok(ValidatedPipeClient { pid, session_id })
    }

    /// Enforces the agent or companion role's active-console session policy.
    pub fn validate_pipe_client_session(
        raw_handle: RawHandle,
        role: PipeRole,
        active_console_session: Option<u32>,
    ) -> Result<ValidatedPipeClient, IpcError> {
        let client = pipe_client(raw_handle)?;
        check_pipe_client_session(role, client.pid, client.session_id, active_console_session)
    }

    fn client_token(pipe: BorrowedHandle<'_>) -> io::Result<OwnedHandle> {
        let mut token = HANDLE::default();
        // SAFETY: pipe owns a connected server handle. Only open a query handle to
        // the thread's client token while impersonating; never await or do service
        // work before returning the thread to the service identity.
        unsafe {
            ImpersonateNamedPipeClient(HANDLE(pipe.as_raw_handle())).map_err(win32_io_error)?;
            let opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token);
            if RevertToSelf().is_err() {
                // Continuing would leave the runtime thread under the client's identity.
                std::process::abort();
            }
            opened.map_err(win32_io_error)?;
            Ok(OwnedHandle::from_raw_handle(token.0))
        }
    }

    /// Reads the token of the client that wrote Hello, and binds subsequent
    /// request authentication to that console SID.
    pub(crate) fn authenticate_companion_sid(
        pipe: &NamedPipeServer,
        client: ValidatedPipeClient,
    ) -> Result<AuthenticatedCompanion, IpcError> {
        let sid = active_companion_token(pipe.as_handle(), client)?.1;
        // Keep a query handle to the same server endpoint after the transport is split.
        let pipe = pipe.as_handle().try_clone_to_owned()?;
        let expected_sid = sid.clone();
        Ok(AuthenticatedCompanion {
            sid,
            request_privilege: Box::new(move |operator_sid| {
                let (handle, sid) = active_companion_token(pipe.as_handle(), client)?;
                if sid != expected_sid {
                    return Err(IpcError::UnauthorizedClient(
                        "companion request token SID changed".into(),
                    ));
                }
                classify_pipe_token(&handle, &sid, client.session_id, operator_sid)
            }),
        })
    }

    fn active_companion_token(
        pipe: BorrowedHandle<'_>,
        client: ValidatedPipeClient,
    ) -> Result<(OwnedHandle, String), IpcError> {
        let handle = client_token(pipe)?;
        let token = HANDLE(handle.as_raw_handle());
        // SAFETY: TokenSessionId writes a u32.
        let token_session: u32 = unsafe { fixed_token_info(token, TokenSessionId) }?;
        // SAFETY: the session query takes no parameters.
        let active = normalize_console_session(unsafe { WTSGetActiveConsoleSessionId() });
        if active != Some(client.session_id) || token_session != client.session_id {
            return Err(IpcError::UnauthorizedClient(
                "not the active console token session".into(),
            ));
        }
        let sid = token_user_sid(token)?;
        let mut console = HANDLE::default();
        // SAFETY: WTSQueryUserToken writes an owned handle on success.
        unsafe { WTSQueryUserToken(client.session_id, &mut console) }.map_err(win32_io_error)?;
        let console = unsafe { OwnedHandle::from_raw_handle(console.0) };
        if sid != token_user_sid(HANDLE(console.as_raw_handle()))?
            || normalize_console_session(unsafe { WTSGetActiveConsoleSessionId() }) != active
        {
            return Err(IpcError::UnauthorizedClient(
                "not the active console user SID".into(),
            ));
        }
        Ok((handle, sid))
    }

    fn token_has_group(token: HANDLE, group: WELL_KNOWN_SID_TYPE) -> io::Result<bool> {
        let mut storage = [0u32; SECURITY_MAX_SID_SIZE as usize / size_of::<u32>()];
        let mut bytes = SECURITY_MAX_SID_SIZE;
        let sid = PSID(storage.as_mut_ptr().cast());
        let mut enabled = BOOL::default();
        // SAFETY: storage is aligned and large enough for a SID; token is a queryable
        // impersonation token. CheckTokenMembership excludes disabled and deny-only SIDs.
        unsafe {
            CreateWellKnownSid(group, None, Some(sid), &mut bytes).map_err(win32_io_error)?;
            CheckTokenMembership(Some(token), sid, &mut enabled).map_err(win32_io_error)?;
        }
        Ok(enabled.as_bool())
    }

    fn token_user_sid(token: HANDLE) -> io::Result<String> {
        let mut bytes = 0u32;
        // SAFETY: a null buffer and zero capacity query the required buffer size.
        match unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut bytes) } {
            Err(err) if err.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {}
            Err(err) => return Err(win32_io_error(err)),
            Ok(()) => return Err(io::Error::other("TokenUser returned no data")),
        }
        let mut storage = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        let mut text_sid = PWSTR::null();
        // SAFETY: storage is aligned for TOKEN_USER and large enough for its trailing SID.
        // ConvertSidToStringSidW writes an owned NUL-terminated string on success.
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(storage.as_mut_ptr().cast()),
                bytes,
                &mut bytes,
            )
            .map_err(win32_io_error)?;
            let user = &*storage.as_ptr().cast::<TOKEN_USER>();
            ConvertSidToStringSidW(user.User.Sid, &mut text_sid).map_err(win32_io_error)?;
            let sid = text_sid.to_string();
            let _ = LocalFree(Some(HLOCAL(text_sid.0.cast())));
            sid.map_err(io::Error::other)
        }
    }

    /// SAFETY: `class` must produce a value with the FFI layout of `T`.
    unsafe fn fixed_token_info<T: Default>(
        token: HANDLE,
        class: TOKEN_INFORMATION_CLASS,
    ) -> io::Result<T> {
        let mut info = T::default();
        let mut bytes = 0;
        // SAFETY: the caller specifies the right layout, and info is writable.
        unsafe {
            GetTokenInformation(
                token,
                class,
                Some((&mut info as *mut T).cast::<c_void>()),
                size_of::<T>() as u32,
                &mut bytes,
            )
        }
        .map_err(win32_io_error)?;
        Ok(info)
    }

    fn authentication_id(token: HANDLE) -> io::Result<LUID> {
        // SAFETY: TokenStatistics writes a TOKEN_STATISTICS.
        let info: TOKEN_STATISTICS = unsafe { fixed_token_info(token, TokenStatistics) }?;
        Ok(info.AuthenticationId)
    }

    fn is_physical_console_logon(token: HANDLE, session_id: u32) -> io::Result<bool> {
        // SAFETY: TokenSessionId writes a u32.
        let token_session: u32 = unsafe { fixed_token_info(token, TokenSessionId) }?;
        if token_session != session_id
            || !token_has_group(token, WinInteractiveSid)?
            || token_has_group(token, WinRemoteLogonIdSid)?
        {
            return Ok(false);
        }

        // Match the exact WTS logon, not just the account SID or a token running
        // in the same terminal session. This excludes separate SSH/RDP logons.
        let mut console = HANDLE::default();
        // SAFETY: console is a writable output. WTSQueryUserToken requires LocalSystem.
        if unsafe { WTSQueryUserToken(session_id, &mut console) }.is_err() {
            return Ok(false);
        }
        // SAFETY: successful WTSQueryUserToken returned an owned token handle.
        let console = unsafe { OwnedHandle::from_raw_handle(console.0) };
        Ok(authentication_id(token)? == authentication_id(HANDLE(console.as_raw_handle()))?)
    }

    /// Authorizes the token attached to the last message read from the dedicated
    /// CLI pipe. Call after reading a request, before dispatch, and re-evaluate
    /// for each privileged request rather than caching across console changes.
    /// No identity or session field supplied in protocol messages is trusted.
    pub fn validate_cli_pipe_client(
        pipe: &NamedPipeServer,
        operator_sid: Option<&str>,
    ) -> Result<CliPrivilegeTier, IpcError> {
        let client = pipe_client(pipe.as_raw_handle())?;
        if client.pid == 0 {
            return Err(IpcError::UnauthorizedClient(
                "client PID must be non-zero".to_owned(),
            ));
        }
        let handle = client_token(pipe.as_handle()).map_err(|err| {
            IpcError::UnauthorizedClient(format!("could not authenticate CLI pipe token: {err}"))
        })?;
        let token = HANDLE(handle.as_raw_handle());
        let sid = token_user_sid(token)?;
        classify_pipe_token(&handle, &sid, client.session_id, operator_sid)
    }

    fn classify_pipe_token(
        handle: &OwnedHandle,
        sid: &str,
        session_id: u32,
        operator_sid: Option<&str>,
    ) -> Result<CliPrivilegeTier, IpcError> {
        let token = HANDLE(handle.as_raw_handle());
        let administrator = token_has_group(token, WinBuiltinAdministratorsSid)?;
        // SAFETY: this API takes no parameters and returns the live console session.
        let active = normalize_console_session(unsafe { WTSGetActiveConsoleSessionId() });
        let candidate =
            classify_cli_privilege(sid, administrator, true, session_id, active, operator_sid);
        if candidate != CliPrivilegeTier::AuthorizedOperator {
            return Ok(candidate);
        }
        let is_console_logon = is_physical_console_logon(token, session_id)?;
        // Re-read after the WTS lookup to avoid granting Operator if the console changed.
        // SAFETY: the session query takes no parameters.
        let live_console = normalize_console_session(unsafe { WTSGetActiveConsoleSessionId() });
        Ok(classify_cli_privilege(
            sid,
            administrator,
            is_console_logon,
            session_id,
            live_console,
            operator_sid,
        ))
    }

    /// Opens an overlapped Tokio Named Pipe client handle to `pipe_name` using
    /// explicit client-only access rights (`FILE_GENERIC_READ | FILE_WRITE_DATA |
    /// FILE_WRITE_ATTRIBUTES`, never `GENERIC_WRITE`) so interactive companions
    /// match the hardened `0x0012019b` DACL without requesting `FILE_CREATE_PIPE_INSTANCE`.
    /// The raw open preserves that access mask and sets the same identification
    /// QoS as Tokio's `ClientOptions::security_qos_flags`.
    pub fn open_named_pipe_client(pipe_name: &str) -> io::Result<NamedPipeClient> {
        let wide_name = encode_wide(pipe_name);
        let desired_access = (FILE_GENERIC_READ | FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES).0;
        // SAFETY: `wide_name` is a NUL-terminated UTF-16 string; `CreateFileW` opens an existing
        // local Named Pipe instance in overlapped mode with explicit client access rights.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide_name.as_ptr()),
                desired_access,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                None,
            )
        }
        .map_err(win32_io_error)?;

        // SAFETY: `handle` is a valid overlapped client pipe handle. `NamedPipeClient::from_raw_handle`
        // takes ownership via Mio's `NamedPipe` before fallible I/O registration, so it owns closing
        // `handle` on both `Ok` and `Err`.
        unsafe { NamedPipeClient::from_raw_handle(handle.0 as RawHandle) }
    }

    /// Connects to a local Named Pipe, retrying transient `ERROR_PIPE_BUSY` and
    /// `ERROR_FILE_NOT_FOUND` until `timeout` expires.
    pub async fn connect_named_pipe_with_retry(
        pipe_name: &str,
        timeout: Duration,
    ) -> io::Result<NamedPipeClient> {
        let deadline = Instant::now() + timeout;
        loop {
            match open_named_pipe_client(pipe_name) {
                Ok(client) => return Ok(client),
                Err(err) => {
                    let retryable = super::is_retryable_named_pipe_connect_code(err.raw_os_error());
                    if !retryable || Instant::now() >= deadline {
                        return Err(err);
                    }
                    tokio::time::sleep(CONNECT_RETRY_DELAY).await;
                }
            }
        }
    }

    /// Verifies that the OS-reported Named Pipe server PID matches the
    /// authoritative SCM service PID before any protocol frame is exchanged.
    pub fn verify_named_pipe_server_pid(
        raw_handle: RawHandle,
        expected_service_pid: u32,
    ) -> Result<(), IpcError> {
        if expected_service_pid == 0 {
            return Err(IpcError::UnauthorizedClient(
                "expected SCM service PID is zero".to_owned(),
            ));
        }
        let handle = HANDLE(raw_handle);
        let mut server_pid = 0u32;
        // SAFETY: `handle` is an open Named Pipe client handle.
        unsafe { GetNamedPipeServerProcessId(handle, &mut server_pid) }.map_err(|err| {
            IpcError::UnauthorizedClient(format!("GetNamedPipeServerProcessId failed: {err}"))
        })?;
        if server_pid == 0 || server_pid != expected_service_pid {
            return Err(IpcError::UnauthorizedClient(format!(
                "pipe server PID mismatch: OS reported {server_pid}, expected SCM service PID {expected_service_pid}"
            )));
        }
        Ok(())
    }

    /// Connects to a Named Pipe with retry and immediately authenticates that
    /// the pipe server's OS PID matches `expected_service_pid` before returning.
    pub async fn connect_authenticated_service_pipe_with_retry(
        pipe_name: &str,
        expected_service_pid: u32,
        timeout: Duration,
    ) -> Result<NamedPipeClient, IpcError> {
        let client = connect_named_pipe_with_retry(pipe_name, timeout)
            .await
            .map_err(IpcError::Io)?;
        verify_named_pipe_server_pid(client.as_raw_handle(), expected_service_pid)?;
        Ok(client)
    }

    /// Continuous multi-instance hardened Named Pipe listener with zero accept gap.
    pub struct HardenedPipeListener {
        pipe_name: String,
        role: PipeRole,
        pending: NamedPipeServer,
    }

    impl HardenedPipeListener {
        /// Creates the first hardened server instance (`FILE_FLAG_FIRST_PIPE_INSTANCE`).
        pub fn bind(pipe_name: String, role: PipeRole) -> io::Result<Self> {
            let pending = create_hardened_named_pipe_server(&pipe_name, role, true)?;
            Ok(Self {
                pipe_name,
                role,
                pending,
            })
        }

        pub fn pipe_name(&self) -> &str {
            &self.pipe_name
        }

        pub fn role(&self) -> PipeRole {
            self.role
        }

        async fn accept_connected(&mut self) -> io::Result<NamedPipeServer> {
            self.pending.connect().await?;
            let next = create_hardened_named_pipe_server(&self.pipe_name, self.role, false)?;
            Ok(std::mem::replace(&mut self.pending, next))
        }

        /// Accepts a CLI connection for token validation after reading its first request.
        /// This does not authorize requests: call `validate_cli_pipe_client` before dispatch.
        pub async fn accept_cli(&mut self) -> io::Result<NamedPipeServer> {
            if self.role != PipeRole::Cli {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected a CLI pipe",
                ));
            }
            self.accept_connected().await
        }

        /// Waits for the next client connection, pre-allocates the replacement
        /// server instance immediately, and validates the client's session ID
        /// against `active_console_session`.
        pub async fn accept_validated<F>(
            &mut self,
            mut current_active_session: F,
        ) -> io::Result<(NamedPipeServer, Result<ValidatedPipeClient, IpcError>)>
        where
            F: FnMut() -> Option<u32>,
        {
            let connected = self.accept_connected().await?;
            let validation = validate_pipe_client_session(
                connected.as_raw_handle(),
                self.role,
                current_active_session(),
            );
            Ok((connected, validation))
        }
    }
}

#[cfg(windows)]
pub(crate) use win_pipe::authenticate_companion_sid;

#[cfg(windows)]
pub use win_pipe::{
    HardenedPipeListener, connect_authenticated_service_pipe_with_retry,
    connect_named_pipe_with_retry, create_hardened_named_pipe_server, open_named_pipe_client,
    validate_cli_pipe_client, validate_pipe_client_session, verify_named_pipe_server_pid,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn user_registration_completes_before_welcome_is_observable() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let (mut client, mut server) = tokio::io::duplex(4096);
        let registered = Arc::new(AtomicBool::new(false));
        let registration = Arc::clone(&registered);
        let server_task = tokio::spawn(async move {
            let leases = LeaseRegistry::new();
            let shutdown = CancellationToken::new();
            let session_cancel = CancellationToken::new();
            complete_user_server_handshake_with_registration(
                &mut server,
                &mut FrameReader::new(),
                ValidatedPipeClient {
                    pid: 1234,
                    session_id: 1,
                },
                "MioCubeHostService",
                &leases,
                &shutdown,
                &session_cancel,
                HANDSHAKE_TIMEOUT,
                WRITE_TIMEOUT,
                || Some(1),
                |_, _| Ok(None),
                |role, _| {
                    assert_eq!(role, PipeRole::UserCompanion);
                    registration.store(true, Ordering::SeqCst);
                    Ok(())
                },
            )
            .await
        });
        write_control_with_timeout(
            &mut client,
            &ControlMessage::Hello {
                role: PipeRole::UserCompanion,
                pid: 1234,
                session_id: 1,
                protocol_version: IPC_VERSION,
            },
            WRITE_TIMEOUT,
        )
        .await
        .unwrap();
        let frame = FrameReader::new().read_frame(&mut client).await.unwrap();
        assert!(matches!(
            frame,
            IpcFrame::Control(ControlMessage::Welcome { .. })
        ));
        assert!(registered.load(Ordering::SeqCst));
        assert!(server_task.await.unwrap().unwrap().is_some());
    }

    #[test]
    fn cli_privilege_requires_both_operator_sid_and_active_physical_console_logon() {
        use CliPrivilegeTier::{Admin, AuthorizedOperator, ReadOnlyUser};

        let operator = "S-1-5-21-1-2-3-1001";
        let other_user = "S-1-5-21-1-2-3-1002";
        for (sid, admin, console, session, active, configured_sid, expected) in [
            ("S-1-5-18", false, false, 0, None, None, Admin),
            (other_user, true, false, 42, Some(1), None, Admin),
            (
                operator,
                false,
                true,
                1,
                Some(1),
                Some(operator),
                AuthorizedOperator,
            ),
            (
                other_user,
                false,
                true,
                1,
                Some(1),
                Some(operator),
                ReadOnlyUser,
            ),
            (operator, false, true, 1, Some(1), None, ReadOnlyUser),
            (
                operator,
                false,
                true,
                2,
                Some(1),
                Some(operator),
                ReadOnlyUser,
            ),
            (
                operator,
                false,
                false,
                1,
                Some(1),
                Some(operator),
                ReadOnlyUser,
            ),
            (
                operator,
                false,
                false,
                0,
                Some(1),
                Some(operator),
                ReadOnlyUser,
            ),
            (
                operator,
                false,
                true,
                0,
                Some(0),
                Some(operator),
                ReadOnlyUser,
            ),
            (operator, false, true, 1, None, Some(operator), ReadOnlyUser),
        ] {
            assert_eq!(
                classify_cli_privilege(sid, admin, console, session, active, configured_sid),
                expected,
                "SID {sid}, admin {admin}, console {console}, session {session}, active {active:?}",
            );
        }
    }

    #[test]
    fn cli_pipe_requires_its_own_token_authentication() {
        assert_eq!(PipeRole::Cli.sddl(), CLI_PIPE_SDDL);
        assert!(matches!(
            check_pipe_client_session(PipeRole::Cli, 123, 1, Some(1)),
            Err(IpcError::UnauthorizedClient(_))
        ));
    }

    #[tokio::test]
    async fn file_data_hello_requires_the_active_console_companion() {
        let role = PipeRole::UserFileData;
        assert_eq!(role.sddl(), USER_COMPANION_PIPE_SDDL);
        assert_eq!(serde_json::to_value(role).unwrap(), "user_file_data");

        let leases = LeaseRegistry::new();
        let companion = ConnectionLeaseGuard::allocate(leases.clone());
        companion
            .try_acquire(LeaseKind::UserCompanion {
                pid: 1234,
                session_id: 1,
            })
            .unwrap();
        let shutdown = CancellationToken::new();
        let session_cancel = CancellationToken::new();

        for (pid, session_id, authorized) in [(1234, 1, true), (1235, 1, false), (1234, 2, false)] {
            let (mut client, mut server) = tokio::io::duplex(4096);
            // All clients claim to be the companion; only the kernel identity counts.
            write_control(
                &mut client,
                &ControlMessage::Hello {
                    role,
                    pid: 1234,
                    session_id: 1,
                    protocol_version: IPC_VERSION,
                },
            )
            .await
            .unwrap();
            let result = complete_user_server_handshake(
                &mut server,
                &mut FrameReader::new(),
                ValidatedPipeClient { pid, session_id },
                "MioCubeHostService",
                &leases,
                &shutdown,
                &session_cancel,
                HANDSHAKE_TIMEOUT,
                WRITE_TIMEOUT,
                || Some(1),
            )
            .await;

            if authorized {
                assert!(matches!(result, Ok(Some((PipeRole::UserFileData, _)))));
            } else {
                assert!(matches!(result, Err(IpcError::UnauthorizedClient(_))));
            }
        }
    }

    #[test]
    fn sddl_constants_match_hardened_security_spec() {
        assert_eq!(PipeRole::Agent.sddl(), "D:P(A;;GA;;;SY)");
        assert_eq!(
            PipeRole::UserCompanion.sddl(),
            "D:P(A;;GA;;;SY)(A;;0x0012019b;;;IU)"
        );
        // Verify 0x0012019b strictly excludes FILE_CREATE_PIPE_INSTANCE (0x4).
        assert_eq!(
            USER_COMPANION_IU_ACCESS_MASK & FILE_CREATE_PIPE_INSTANCE_BIT,
            0
        );
        // Verify it includes FILE_GENERIC_READ (0x00120089), FILE_WRITE_DATA (0x2),
        // FILE_WRITE_EA (0x10), and FILE_WRITE_ATTRIBUTES (0x100).
        assert_eq!(
            USER_COMPANION_IU_ACCESS_MASK,
            0x0012_0089 | 0x0000_0002 | 0x0000_0010 | 0x0000_0100
        );
    }

    #[test]
    fn client_session_validation_enforces_active_console_session() {
        assert_eq!(
            check_pipe_client_session(PipeRole::UserCompanion, 1234, 1, Some(1)).unwrap(),
            ValidatedPipeClient {
                pid: 1234,
                session_id: 1,
            }
        );
        assert_eq!(
            check_pipe_client_session(PipeRole::Agent, 5678, 1, Some(1)).unwrap(),
            ValidatedPipeClient {
                pid: 5678,
                session_id: 1,
            }
        );

        assert!(matches!(
            check_pipe_client_session(PipeRole::UserCompanion, 1234, 2, Some(1)),
            Err(IpcError::UnauthorizedClient(_))
        ));
        assert!(matches!(
            check_pipe_client_session(PipeRole::UserCompanion, 1234, 0, Some(0)),
            Err(IpcError::UnauthorizedClient(_))
        ));
        assert!(matches!(
            check_pipe_client_session(PipeRole::UserCompanion, 1234, 1, None),
            Err(IpcError::UnauthorizedClient(_))
        ));
        assert!(matches!(
            check_pipe_client_session(PipeRole::Agent, 5678, 2, Some(1)),
            Err(IpcError::UnauthorizedClient(_))
        ));
        assert!(matches!(
            check_pipe_client_session(PipeRole::Agent, 0, 1, Some(1)),
            Err(IpcError::UnauthorizedClient(_))
        ));
    }

    #[tokio::test]
    async fn duplex_round_trips_all_control_and_binary_frames() {
        let (mut client, mut server) = tokio::io::duplex(64 * 1024);

        let messages = vec![
            IpcFrame::Control(ControlMessage::Hello {
                role: PipeRole::UserCompanion,
                pid: 4242,
                session_id: 1,
                protocol_version: IPC_VERSION,
            }),
            IpcFrame::Control(ControlMessage::Welcome {
                service_name: "MioCubeHostService".to_owned(),
                service_pid: 100,
                active_console_session: Some(1),
                protocol_version: IPC_VERSION,
            }),
            IpcFrame::Control(ControlMessage::Ping { seq: 7 }),
            IpcFrame::Control(ControlMessage::Pong { seq: 7 }),
            IpcFrame::Control(ControlMessage::AcquireLease {
                lease: LeaseKind::StreamInputSuspension { peer: [0x5A; 32] },
            }),
            IpcFrame::Control(ControlMessage::ReleaseLease {
                lease: LeaseKind::StreamInputSuspension { peer: [0x5A; 32] },
            }),
            IpcFrame::Control(ControlMessage::StartupRecoveryReport {
                interactive_available: true,
                display_modes_restored: 1,
                display_error: None,
                audio_mute_restored: true,
                audio_error: None,
            }),
            IpcFrame::Control(ControlMessage::Shutdown {
                reason: Some("service_stop".to_owned()),
            }),
            IpcFrame::Binary(BinaryFrame {
                channel: BinaryChannelKind::VideoFrame,
                payload: vec![0x00, 0x00, 0x00, 0x01, 0x67, 0x42],
            }),
            IpcFrame::Binary(BinaryFrame {
                channel: BinaryChannelKind::AudioFrame,
                payload: vec![0xAA; 160],
            }),
            IpcFrame::Binary(BinaryFrame {
                channel: BinaryChannelKind::CursorUpdate,
                payload: vec![1, 2, 3],
            }),
            IpcFrame::Binary(BinaryFrame {
                channel: BinaryChannelKind::DesktopInputEvent,
                payload: vec![9, 8, 7, 6],
            }),
            IpcFrame::Binary(BinaryFrame {
                channel: BinaryChannelKind::FileChunk,
                payload: vec![0xEF; 4096],
            }),
            IpcFrame::Binary(BinaryFrame {
                channel: BinaryChannelKind::ClipboardChunk,
                payload: Vec::new(),
            }),
        ];

        let expected = messages.clone();
        let writer_task = tokio::spawn(async move {
            for frame in messages {
                write_frame(&mut client, &frame).await.unwrap();
            }
        });

        let mut reader = FrameReader::new();
        let mut received = Vec::with_capacity(expected.len());
        for _ in 0..expected.len() {
            received.push(reader.read_frame(&mut server).await.unwrap());
        }
        writer_task.await.unwrap();
        assert_eq!(received, expected);
    }

    #[tokio::test]
    async fn rejects_invalid_magic_unsupported_version_and_oversized_frames() {
        let (mut tx, mut rx) = tokio::io::duplex(1024);
        tx.write_all(b"BAD!\x01\x00\x01\x00\x00\x00\x00\x00")
            .await
            .unwrap();
        assert!(matches!(
            read_frame(&mut rx).await,
            Err(IpcError::InvalidMagic([b'B', b'A', b'D', b'!']))
        ));

        let (mut tx, mut rx) = tokio::io::duplex(1024);
        let mut hdr = [0u8; FRAME_HEADER_BYTES];
        hdr[0..4].copy_from_slice(&FRAME_MAGIC);
        hdr[4..6].copy_from_slice(&99u16.to_le_bytes());
        hdr[6] = FrameKind::ControlJson as u8;
        tx.write_all(&hdr).await.unwrap();
        assert!(matches!(
            read_frame(&mut rx).await,
            Err(IpcError::UnsupportedVersion(99))
        ));

        let (mut tx, mut rx) = tokio::io::duplex(1024);
        let mut hdr = [0u8; FRAME_HEADER_BYTES];
        hdr[0..4].copy_from_slice(&FRAME_MAGIC);
        hdr[4..6].copy_from_slice(&IPC_VERSION.to_le_bytes());
        hdr[6] = 250;
        tx.write_all(&hdr).await.unwrap();
        assert!(matches!(
            read_frame(&mut rx).await,
            Err(IpcError::UnknownFrameKind(250))
        ));

        let (mut tx, mut rx) = tokio::io::duplex(1024);
        let mut hdr = [0u8; FRAME_HEADER_BYTES];
        hdr[0..4].copy_from_slice(&FRAME_MAGIC);
        hdr[4..6].copy_from_slice(&IPC_VERSION.to_le_bytes());
        hdr[6] = FrameKind::BinaryPayload as u8;
        hdr[8..12].copy_from_slice(&((MAX_FRAME_BYTES as u32) + 1).to_le_bytes());
        tx.write_all(&hdr).await.unwrap();
        assert!(matches!(
            read_frame(&mut rx).await,
            Err(IpcError::FrameTooLarge {
                size,
                limit: MAX_FRAME_BYTES,
            }) if size == MAX_FRAME_BYTES + 1
        ));

        let (mut tx, _rx) = tokio::io::duplex(1024);
        let huge = vec![0u8; MAX_FRAME_BYTES + 1];
        assert!(matches!(
            write_raw_frame(&mut tx, FrameKind::BinaryPayload, &huge).await,
            Err(IpcError::FrameTooLarge { .. })
        ));
    }

    #[tokio::test]
    async fn frame_reader_is_cancel_safe_across_split_writes_and_detects_partial_eof() {
        let (mut tx, mut rx) = tokio::io::duplex(1024);
        let msg = ControlMessage::Ping { seq: 123456 };
        let payload = serde_json::to_vec(&msg).unwrap();
        let mut wire = Vec::with_capacity(FRAME_HEADER_BYTES + payload.len());
        wire.extend_from_slice(&FRAME_MAGIC);
        wire.extend_from_slice(&IPC_VERSION.to_le_bytes());
        wire.push(FrameKind::ControlJson as u8);
        wire.push(0);
        wire.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        wire.extend_from_slice(&payload);

        // Trickle the frame in small chunks while cancelling select! on a short timer.
        let writer = tokio::spawn(async move {
            for chunk in wire.chunks(3) {
                tx.write_all(chunk).await.unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // Also write a truncated second frame and close stream to verify partial-EOF detection.
            tx.write_all(&FRAME_MAGIC).await.unwrap();
            tx.shutdown().await.unwrap();
        });

        let mut reader = FrameReader::new();
        let mut tick = tokio::time::interval(Duration::from_millis(2));
        let mut cancelled_ticks = 0u32;
        let decoded = loop {
            tokio::select! {
                _ = tick.tick() => {
                    cancelled_ticks += 1;
                }
                res = reader.read_control(&mut rx) => {
                    break res.unwrap();
                }
            }
        };
        assert_eq!(decoded, msg);
        assert!(
            cancelled_ticks > 0,
            "expected select! cancellations mid-frame"
        );

        // Second read must report UnexpectedEof for the truncated trailing bytes.
        let err = reader.read_control(&mut rx).await.unwrap_err();
        assert!(matches!(
            err,
            IpcError::Io(ref io_err) if io_err.kind() == io::ErrorKind::UnexpectedEof
        ));
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn server_enforces_mandatory_hello_handshake_and_deadline() {
        // 1. Sending Ping before Hello is rejected.
        let (mut client, server) = tokio::io::duplex(8 * 1024);
        let leases = LeaseRegistry::new();
        let (_tx, rx) = watch::channel(Some(1));
        let server_task = tokio::spawn(serve_ipc_connection(
            server,
            ConnectionServeConfig {
                role: PipeRole::UserCompanion,
                client: ValidatedPipeClient {
                    pid: 100,
                    session_id: 1,
                },
                service_name: "MioCubeHostService".to_owned(),
                leases: leases.clone(),
                active_session_rx: rx.clone(),
                shutdown: CancellationToken::new(),
                session_cancel: CancellationToken::new(),
                handshake_timeout: Duration::from_secs(2),
                write_timeout: Duration::from_secs(2),
            },
            || Some(1),
        ));

        write_control(&mut client, &ControlMessage::Ping { seq: 1 })
            .await
            .unwrap();
        let reply = read_control(&mut client).await.unwrap();
        assert!(matches!(reply, ControlMessage::Shutdown { .. }));
        assert!(matches!(
            server_task.await.unwrap(),
            Err(IpcError::ProtocolViolation(_))
        ));
        assert_eq!(leases.total_lease_count(), 0);

        // 2. Handshake deadline expires if client sends nothing.
        let (_silent_client, server) = tokio::io::duplex(8 * 1024);
        let result = serve_ipc_connection(
            server,
            ConnectionServeConfig {
                role: PipeRole::UserCompanion,
                client: ValidatedPipeClient {
                    pid: 101,
                    session_id: 1,
                },
                service_name: "MioCubeHostService".to_owned(),
                leases: leases.clone(),
                active_session_rx: rx,
                shutdown: CancellationToken::new(),
                session_cancel: CancellationToken::new(),
                handshake_timeout: Duration::from_millis(40),
                write_timeout: Duration::from_secs(2),
            },
            || Some(1),
        )
        .await;
        assert!(matches!(result, Err(IpcError::Timeout(_))));
        assert_eq!(leases.total_lease_count(), 0);
    }

    #[tokio::test]
    async fn server_enforces_role_allowlist_and_server_owned_companion_identity() {
        // UserCompanion: server registers kernel identity, allows StreamInputSuspension,
        // rejects caller-supplied UserCompanion lease, and rejects Agent-only StartupRecoveryReport.
        let (mut client, server) = tokio::io::duplex(16 * 1024);
        let leases = LeaseRegistry::new();
        let (_tx, rx) = watch::channel(Some(1));
        let server_task = tokio::spawn(serve_ipc_connection(
            server,
            ConnectionServeConfig {
                role: PipeRole::UserCompanion,
                client: ValidatedPipeClient {
                    pid: 4321,
                    session_id: 1,
                },
                service_name: "MioCubeHostService".to_owned(),
                leases: leases.clone(),
                active_session_rx: rx.clone(),
                shutdown: CancellationToken::new(),
                session_cancel: CancellationToken::new(),
                handshake_timeout: Duration::from_secs(2),
                write_timeout: Duration::from_secs(2),
            },
            || Some(1),
        ));

        // Client claims spoofed PID/session in Hello; server MUST ignore it and use kernel identity (4321, 1).
        write_control(
            &mut client,
            &ControlMessage::Hello {
                role: PipeRole::UserCompanion,
                pid: 9999,
                session_id: 99,
                protocol_version: IPC_VERSION,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            read_control(&mut client).await.unwrap(),
            ControlMessage::Welcome { .. }
        ));
        assert_eq!(leases.active_user_companion(), Some((4321, 1)));

        // Caller-supplied UserCompanion lease MUST be rejected.
        write_control(
            &mut client,
            &ControlMessage::AcquireLease {
                lease: LeaseKind::UserCompanion {
                    pid: 8888,
                    session_id: 2,
                },
            },
        )
        .await
        .unwrap();
        match read_control(&mut client).await.unwrap() {
            ControlMessage::LeaseAck {
                acquired, message, ..
            } => {
                assert!(!acquired);
                assert!(message.is_some());
            }
            other => panic!("unexpected response: {other:?}"),
        }
        assert_eq!(leases.active_user_companion(), Some((4321, 1)));

        // StreamInputSuspension is allowed for valid Ed25519 peer keys.
        let peer = *p2panda_core::SigningKey::from_bytes(&[0x42; 32])
            .verifying_key()
            .as_bytes();
        write_control(
            &mut client,
            &ControlMessage::AcquireLease {
                lease: LeaseKind::StreamInputSuspension { peer },
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            read_control(&mut client).await.unwrap(),
            ControlMessage::LeaseAck { acquired: true, .. }
        ));
        assert!(leases.is_input_suspended_for(&peer));

        // Agent-only StartupRecoveryReport sent by UserCompanion closes connection with ProtocolViolation.
        write_control(
            &mut client,
            &ControlMessage::StartupRecoveryReport {
                interactive_available: true,
                display_modes_restored: 0,
                display_error: None,
                audio_mute_restored: false,
                audio_error: None,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            read_control(&mut client).await.unwrap(),
            ControlMessage::Shutdown { .. }
        ));
        assert!(matches!(
            server_task.await.unwrap(),
            Err(IpcError::ProtocolViolation(_))
        ));
        // All leases released automatically on disconnect.
        assert_eq!(leases.total_lease_count(), 0);
        assert_eq!(leases.active_user_companion(), None);
        assert!(!leases.is_input_suspended_for(&peer));

        // Agent role: accepts StartupRecoveryReport, rejects AcquireLease.
        let (mut agent_client, agent_server) = tokio::io::duplex(16 * 1024);
        let agent_task = tokio::spawn(serve_ipc_connection(
            agent_server,
            ConnectionServeConfig {
                role: PipeRole::Agent,
                client: ValidatedPipeClient {
                    pid: 7000,
                    session_id: 1,
                },
                service_name: "MioCubeHostService".to_owned(),
                leases: leases.clone(),
                active_session_rx: rx,
                shutdown: CancellationToken::new(),
                session_cancel: CancellationToken::new(),
                handshake_timeout: Duration::from_secs(2),
                write_timeout: Duration::from_secs(2),
            },
            || Some(1),
        ));
        write_control(
            &mut agent_client,
            &ControlMessage::Hello {
                role: PipeRole::Agent,
                pid: 7000,
                session_id: 1,
                protocol_version: IPC_VERSION,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            read_control(&mut agent_client).await.unwrap(),
            ControlMessage::Welcome { .. }
        ));
        write_control(
            &mut agent_client,
            &ControlMessage::StartupRecoveryReport {
                interactive_available: true,
                display_modes_restored: 1,
                display_error: None,
                audio_mute_restored: false,
                audio_error: None,
            },
        )
        .await
        .unwrap();
        write_control(
            &mut agent_client,
            &ControlMessage::AcquireLease {
                lease: LeaseKind::StreamInputSuspension { peer },
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            read_control(&mut agent_client).await.unwrap(),
            ControlMessage::Shutdown { .. }
        ));
        assert!(matches!(
            agent_task.await.unwrap(),
            Err(IpcError::ProtocolViolation(_))
        ));
    }

    #[tokio::test]
    async fn session_revocation_cancels_companion_and_releases_leases_atomically() {
        let (mut client, server) = tokio::io::duplex(16 * 1024);
        let leases = LeaseRegistry::new();
        let peer = *p2panda_core::SigningKey::from_bytes(&[0x99; 32])
            .verifying_key()
            .as_bytes();
        let (_tx, rx) = watch::channel(Some(1));
        let session_cancel = CancellationToken::new();

        let server_task = tokio::spawn(serve_ipc_connection(
            server,
            ConnectionServeConfig {
                role: PipeRole::UserCompanion,
                client: ValidatedPipeClient {
                    pid: 5555,
                    session_id: 1,
                },
                service_name: "MioCubeHostService".to_owned(),
                leases: leases.clone(),
                active_session_rx: rx,
                shutdown: CancellationToken::new(),
                session_cancel: session_cancel.clone(),
                handshake_timeout: Duration::from_secs(2),
                write_timeout: Duration::from_secs(2),
            },
            || Some(1),
        ));

        write_control(
            &mut client,
            &ControlMessage::Hello {
                role: PipeRole::UserCompanion,
                pid: 5555,
                session_id: 1,
                protocol_version: IPC_VERSION,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            read_control(&mut client).await.unwrap(),
            ControlMessage::Welcome { .. }
        ));
        write_control(
            &mut client,
            &ControlMessage::AcquireLease {
                lease: LeaseKind::StreamInputSuspension { peer },
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            read_control(&mut client).await.unwrap(),
            ControlMessage::LeaseAck { acquired: true, .. }
        ));
        assert_eq!(leases.active_user_companion(), Some((5555, 1)));
        assert!(leases.is_input_suspended_for(&peer));

        // Simulate console switch / logoff revoking all active UserCompanion connections.
        session_cancel.cancel();

        let notice = read_control(&mut client).await.unwrap();
        assert!(matches!(
            notice,
            ControlMessage::Shutdown {
                reason: Some(ref r)
            } if r == "console_session_revoked"
        ));
        server_task.await.unwrap().unwrap();
        assert_eq!(leases.total_lease_count(), 0);
        assert_eq!(leases.active_user_companion(), None);
        assert!(!leases.is_input_suspended_for(&peer));
    }

    #[test]
    fn hresult_win32_pipe_connect_errors_classify_as_retryable() {
        let hr_pipe_busy = 0x8007_00E7u32 as i32;
        let hr_file_not_found = 0x8007_0002u32 as i32;
        let hr_access_denied = 0x8007_0005u32 as i32;
        let hr_non_win32 = 0x8000_4005u32 as i32; // E_FAIL

        assert_eq!(decode_win32_error_from_hresult(hr_pipe_busy), 231);
        assert_eq!(decode_win32_error_from_hresult(hr_file_not_found), 2);
        assert_eq!(decode_win32_error_from_hresult(hr_access_denied), 5);
        assert_eq!(decode_win32_error_from_hresult(hr_non_win32), hr_non_win32);
        assert_eq!(decode_win32_error_from_hresult(231), 231);
        assert_eq!(decode_win32_error_from_hresult(2), 2);

        assert!(is_retryable_named_pipe_connect_code(Some(hr_pipe_busy)));
        assert!(is_retryable_named_pipe_connect_code(Some(
            hr_file_not_found
        )));
        assert!(is_retryable_named_pipe_connect_code(Some(231)));
        assert!(is_retryable_named_pipe_connect_code(Some(2)));
        assert!(!is_retryable_named_pipe_connect_code(Some(
            hr_access_denied
        )));
        assert!(!is_retryable_named_pipe_connect_code(Some(5)));
        assert!(!is_retryable_named_pipe_connect_code(Some(hr_non_win32)));
        assert!(!is_retryable_named_pipe_connect_code(None));
    }

    #[tokio::test]
    async fn initial_hello_frame_enforces_tight_64kib_limit_before_allocating() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let claimed_len = (MAX_HELLO_FRAME_BYTES + 1) as u32;
        let mut header = [0u8; FRAME_HEADER_BYTES];
        header[0..4].copy_from_slice(&FRAME_MAGIC);
        header[4..6].copy_from_slice(&IPC_VERSION.to_le_bytes());
        header[6] = FrameKind::ControlJson as u8;
        header[7] = 0;
        header[8..12].copy_from_slice(&claimed_len.to_le_bytes());

        // Write ONLY the 12-byte header without sending any body bytes; the server
        // must reject immediately based on `MAX_HELLO_FRAME_BYTES` without blocking
        // or reserving a multi-megabyte buffer.
        client.write_all(&header).await.unwrap();
        client.flush().await.unwrap();

        let leases = LeaseRegistry::new();
        let shutdown = CancellationToken::new();
        let session_cancel = CancellationToken::new();
        let err = complete_user_server_handshake_with_registration(
            &mut server,
            &mut FrameReader::new(),
            ValidatedPipeClient {
                pid: 4242,
                session_id: 1,
            },
            "MioCubeHostService",
            &leases,
            &shutdown,
            &session_cancel,
            HANDSHAKE_TIMEOUT,
            WRITE_TIMEOUT,
            || Some(1),
            |_, _| Ok(None),
            |_, _| Ok(()),
        )
        .await
        .err()
        .expect("expected FrameTooLarge error");
        assert!(matches!(
            err,
            IpcError::FrameTooLarge {
                size,
                limit,
            } if size == MAX_HELLO_FRAME_BYTES + 1 && limit == MAX_HELLO_FRAME_BYTES
        ));
    }

    #[tokio::test]
    async fn user_viewer_registration_rejection_sends_shutdown_without_welcome() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let leases = LeaseRegistry::new();
        let companion_guard = ConnectionLeaseGuard::allocate(leases.clone());
        companion_guard
            .try_acquire(LeaseKind::UserCompanion {
                pid: 1234,
                session_id: 1,
            })
            .unwrap();

        let leases_srv = leases.clone();
        let server_task = tokio::spawn(async move {
            let shutdown = CancellationToken::new();
            let session_cancel = CancellationToken::new();
            complete_user_server_handshake_with_registration(
                &mut server,
                &mut FrameReader::new(),
                ValidatedPipeClient {
                    pid: 1234,
                    session_id: 1,
                },
                "MioCubeHostService",
                &leases_srv,
                &shutdown,
                &session_cancel,
                HANDSHAKE_TIMEOUT,
                WRITE_TIMEOUT,
                || Some(1),
                |_, _| Ok(None),
                |role, _| {
                    assert_eq!(role, PipeRole::UserViewer);
                    Err(IpcError::UnauthorizedClient(
                        "too many concurrent viewer proxy sessions".to_owned(),
                    ))
                },
            )
            .await
        });

        write_control_with_timeout(
            &mut client,
            &ControlMessage::Hello {
                role: PipeRole::UserViewer,
                pid: 1234,
                session_id: 1,
                protocol_version: IPC_VERSION,
            },
            WRITE_TIMEOUT,
        )
        .await
        .unwrap();

        // Client MUST receive Shutdown directly — never a Welcome followed by Shutdown.
        let reply = FrameReader::new().read_control(&mut client).await.unwrap();
        assert!(matches!(
            reply,
            ControlMessage::Shutdown { reason: Some(ref r) }
                if r.contains("too many concurrent viewer proxy sessions")
        ));
        assert!(matches!(
            server_task.await.unwrap(),
            Err(IpcError::UnauthorizedClient(_))
        ));
        drop(companion_guard);
    }
}

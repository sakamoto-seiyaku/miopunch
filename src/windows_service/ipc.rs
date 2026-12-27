//! Windows Named Pipes, authenticated control sessions and desktop messages.
//! The wire codec and connection-scoped stream leases live in `crate::local_frame`.

#[cfg(any(windows, test))]
use std::io;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use miocube_types::host_ipc::{LocalApiAccessTier, LocalApiHostMode};
use serde::{Deserialize, Serialize};
#[cfg(windows)]
use tokio::net::windows::named_pipe::NamedPipeClient;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::watch,
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use zeroize::Zeroizing;

use super::leases::{ConnectionLeaseGuard, LeaseKind, LeaseRegistry};
#[cfg(windows)]
use super::scm::{ServiceProcessStatus, query_service_process_status};
use crate::{
    desktop_input::{Point, Rect},
    desktop_stream_wire::{
        AudioHostState, AudioResetReason, Codec, DisplayTopology, KeyframeReason, StreamSettings,
    },
    local_api::{LocalApiServer, NodeDirectory, NodeStore, OperatorIdentity},
    local_frame::{self, LeaseError, StreamLeases, encode_json, write_binary_frame},
    native_client::NativeClient,
    native_desktop_input::DesktopInputEndReason,
    path_selection::MemberPathKind,
};

pub(crate) use crate::local_api::access_tier_allows;
pub use crate::local_frame::{
    BinaryChannelKind, BinaryFrame, FRAME_HEADER_BYTES, FRAME_MAGIC, FrameFault as IpcError,
    FrameKind, FrameReader, HANDSHAKE_TIMEOUT, IPC_VERSION, MAX_FRAME_BYTES, MAX_HELLO_FRAME_BYTES,
    WRITE_TIMEOUT, read_raw_frame, write_binary_frame_with_timeout, write_json_frame_with_timeout,
    write_raw_frame,
};

/// Additive Conn #1 Welcome field; old clients ignore it, and an old
/// service's Welcome decodes with support disabled.
#[derive(Serialize, Deserialize)]
pub(crate) struct UserCompanionWelcome {
    #[serde(flatten)]
    pub(crate) control: ControlMessage,
    #[serde(default)]
    pub(crate) encrypted_recovery_export: bool,
}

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
    /// Ephemeral one-shot elevated Admin control helper spawned via UAC from
    /// an interactive desktop companion; never acquires or evicts
    /// `LeaseKind::UserCompanion`.
    UserElevatedControl,
}

impl PipeRole {
    /// Returns the non-inherited SDDL security descriptor string for this role.
    pub const fn sddl(self) -> &'static str {
        match self {
            Self::Agent => AGENT_PIPE_SDDL,
            Self::Cli => CLI_PIPE_SDDL,
            Self::UserCompanion
            | Self::UserViewer
            | Self::UserCollab
            | Self::UserFileData
            | Self::UserElevatedControl => USER_COMPANION_PIPE_SDDL,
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
    /// For agents supporting ordered capture startup. The first candidate
    /// matches settings.codec; only initial_codecs are eligible for fallback.
    StreamStartOffer {
        stream_id: u64,
        settings: StreamSettings,
        host_mute_enabled: bool,
        candidates: Vec<Codec>,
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
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        supported_codecs: Vec<Codec>,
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
    /// Latest-value telemetry for paired agents. Counters start at zero on
    /// each path generation (including A -> B -> A); sample_ms is monotonic
    /// elapsed time from stream start, never a wall clock or a receiver time.
    /// Replace queued observations, do not add their cumulative totals.
    StreamObservation {
        stream_id: u64,
        path_generation: u64,
        sample_ms: u64,
        rtt_ms: Option<u64>,
        packet_loss_total: u64,
        delivered_total: u64,
        route: Option<MemberPathKind>,
        path_id: Option<u32>,
        backlog_resets: u64,
    },
    /// Agent -> Service: host display topology changed mid-stream.
    StreamDisplaysChanged {
        stream_id: u64,
        topology: DisplayTopology,
    },
    /// Agent -> Service: periodic smoothed host encode latency telemetry.
    StreamHostTelemetry {
        stream_id: u64,
        encode_us: u64,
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
    /// Service -> Agent (P0): release older input, then commit this capture.
    StreamInputCommit {
        stream_id: u64,
        reconfigure_epoch: u64,
        input_generation: u64,
    },
    /// Agent -> Service: current interactive desktop snapshot for DesktopInput host adapter.
    DesktopInputSnapshot {
        interactive: bool,
        monitors: Vec<Rect>,
        cursor: Point,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        refresh_hz: Vec<Option<u16>>,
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
        | PipeRole::UserFileData
        | PipeRole::UserElevatedControl => {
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

// Account dedicated LocalAPI streams in the same registry as desktop leases.
// Connection IDs, the global quota and change notifications must stay shared.
impl StreamLeases for LeaseRegistry {
    fn next_connection_id(&self) -> u64 {
        LeaseRegistry::next_connection_id(self)
    }

    fn acquire_stream(&self, id: u64) -> Result<(), LeaseError> {
        self.try_acquire(id, LeaseKind::LocalApiStream { stream_id: id })
            .map_err(|error| LeaseError(error.description()))
    }

    fn release_connection(&self, id: u64) {
        LeaseRegistry::release_connection(self, id);
    }

    fn total_lease_count(&self) -> usize {
        LeaseRegistry::total_lease_count(self)
    }
}

#[cfg(windows)]
const MACHINE_FILE_STAGING: &str = "cli-staging";

struct ServiceAdapter;

impl OperatorIdentity for ServiceAdapter {
    fn live_operator(&self, data_dir: &Path) -> Option<String> {
        super::config::resolve_effective_operator_sid(data_dir)
            .ok()
            .and_then(|op| op.sid().map(str::to_owned))
    }

    fn is_current_operator(&self, data_dir: &Path, caller_id: &str) -> bool {
        self.live_operator(data_dir)
            .is_some_and(|sid| sid.eq_ignore_ascii_case(caller_id))
    }
}

impl NodeStore for ServiceAdapter {
    fn inspect(&self, data_dir: &Path) -> std::io::Result<NodeDirectory> {
        super::config::resolve_node_directory(data_dir)
    }

    #[cfg(windows)]
    fn file_staging_directory(&self, data_dir: &Path) -> io::Result<PathBuf> {
        let staging = data_dir.join(MACHINE_FILE_STAGING);
        if super::config::is_protected_machine_path(&staging)? {
            Ok(staging)
        } else {
            Ok(data_dir.to_owned())
        }
    }
}

// Preserve the constructors used by hosts that already own a service registry.
impl LocalApiServer {
    #[cfg(windows)]
    pub(crate) fn prepare_machine_file_staging(data_dir: &Path) -> io::Result<()> {
        use super::config::{create_protected_directory, is_protected_machine_path};
        use crate::local_api::sweep_file_staging;

        let staging = data_dir.join(MACHINE_FILE_STAGING);
        if !is_protected_machine_path(&staging)? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "CLI staging requires verified machine state",
            ));
        }
        match create_protected_directory(&staging) {
            Ok(pin) => drop(pin),
            // Existing staging was inspected by the SCM state-tree check.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        sweep_file_staging(&staging)?;
        // Earlier service builds allocated these same private names directly
        // in data_dir. Reclaim those after the SCM verified the whole tree.
        sweep_file_staging(data_dir)
    }

    pub fn new_unconfigured(
        data_dir: PathBuf,
        host_mode: LocalApiHostMode,
        operator: Option<String>,
        leases: LeaseRegistry,
    ) -> Self {
        Self::unconfigured(
            data_dir,
            host_mode,
            operator,
            local_frame::LeaseRegistry(Arc::new(leases)),
        )
        .with_service_adapter(ServiceAdapter)
    }

    pub fn new_with_client(
        client: Arc<NativeClient>,
        data_dir: PathBuf,
        host_mode: LocalApiHostMode,
        operator: Option<String>,
        leases: LeaseRegistry,
    ) -> Self {
        Self::with_client(
            client,
            data_dir,
            host_mode,
            operator,
            local_frame::LeaseRegistry(Arc::new(leases)),
        )
        .with_service_adapter(ServiceAdapter)
    }
}

pub(super) enum OwnedFrame {
    Control(ControlMessage),
    Binary(miocube_types::host_ipc::frame::BinaryPayload<Zeroizing<Vec<u8>>>),
}

impl FrameReader {
    /// Retain the checked, wiping frame owner across bounded chunk queues.
    pub(super) async fn read_owned_frame<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<OwnedFrame, IpcError> {
        let (kind, bytes) = self
            .read_zeroizing_frame_with_limit(reader, MAX_FRAME_BYTES)
            .await?;
        match kind {
            FrameKind::ControlJson => Ok(OwnedFrame::Control(serde_json::from_slice(&bytes)?)),
            FrameKind::BinaryPayload => Ok(OwnedFrame::Binary(BinaryFrame::decode_owned(bytes)?)),
        }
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
        FrameKind::BinaryPayload => BinaryFrame::decode(payload).map(IpcFrame::Binary),
    }
}

/// Writes a typed [`IpcFrame`] to `writer`.
pub async fn write_frame<W>(writer: &mut W, frame: &IpcFrame) -> Result<(), IpcError>
where
    W: AsyncWrite + Unpin,
{
    match frame {
        IpcFrame::Control(msg) => write_control(writer, msg).await,
        IpcFrame::Binary(bin) => write_binary_frame(writer, bin.channel, &bin.payload).await,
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

/// Emit a binary record from borrowed parts under one deadline. Pack small
/// protocol headers (video fragments and collaboration chunks) into the MCIP
/// prefix. The writer must retire the pipe on cancellation or write failure.
pub async fn write_binary_parts_with_timeout<W: AsyncWrite + Unpin>(
    writer: &mut W,
    channel: BinaryChannelKind,
    metadata: &[u8],
    body: &[u8],
    timeout: Duration,
) -> Result<(), IpcError> {
    use tokio::io::AsyncWriteExt;

    let size = metadata.len().saturating_add(body.len()).saturating_add(1);
    let header = local_frame::encode_frame_header(FrameKind::BinaryPayload, size)?;
    let mut prefix = [0; FRAME_HEADER_BYTES + 1 + 64];
    prefix[..FRAME_HEADER_BYTES].copy_from_slice(&header);
    prefix[FRAME_HEADER_BYTES] = channel as u8;
    let start = FRAME_HEADER_BYTES + 1;
    let inline = metadata.len().min(prefix.len() - start);
    prefix[start..start + inline].copy_from_slice(&metadata[..inline]);
    tokio::time::timeout(timeout, async {
        writer.write_all(&prefix[..start + inline]).await?;
        writer.write_all(&metadata[inline..]).await?;
        writer.write_all(body).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| IpcError::Timeout("IPC frame write"))??;
    Ok(())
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
                    | PipeRole::UserElevatedControl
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

#[cfg(any(windows, test))]
#[derive(Debug)]
pub(super) enum ServicePipeConnectError<S> {
    NotRunning(S),
    Pipe(IpcError),
    Changed { expected_pid: u32, status: S },
}

#[cfg(any(windows, test))]
fn check_server_pid(expected_pid: u32, server_pid: u32) -> Result<(), IpcError> {
    if server_pid == 0 || server_pid != expected_pid {
        return Err(IpcError::UnauthorizedClient(format!(
            "pipe server PID mismatch: OS reported {server_pid}, expected SCM service PID {expected_pid}"
        )));
    }
    Ok(())
}

#[cfg(any(windows, test))]
async fn connect_verified_service_pipe_with<P, S, F: Future<Output = (S, Option<u32>)>>(
    mut query_status: impl FnMut() -> F,
    open: impl Future<Output = io::Result<P>>,
    server_pid: impl FnOnce(&P) -> Result<u32, IpcError>,
) -> Result<(P, u32), ServicePipeConnectError<S>> {
    use ServicePipeConnectError::{Changed, NotRunning, Pipe};

    let (status, running_pid) = query_status().await;
    let expected_pid = running_pid.ok_or(NotRunning(status))?;
    let pipe = open.await.map_err(|err| Pipe(IpcError::Io(err)))?;
    let kernel_pid = server_pid(&pipe).map_err(Pipe)?;
    check_server_pid(expected_pid, kernel_pid).map_err(Pipe)?;
    let (status, running_pid) = query_status().await;
    if running_pid != Some(expected_pid) {
        return Err(Changed {
            expected_pid,
            status,
        });
    }
    Ok((pipe, expected_pid))
}

/// Returns a companion pipe only if the kernel server PID matches the running
/// service PID observed in SCM both before and after the open.
#[cfg(windows)]
pub(super) async fn connect_verified_service_pipe(
    service_name: &str,
    pipe_name: &str,
    timeout: Duration,
) -> Result<(NamedPipeClient, u32), ServicePipeConnectError<ServiceProcessStatus>> {
    use std::os::windows::io::AsRawHandle;

    connect_verified_service_pipe_with(
        || async {
            // A timed-out caller cannot release a still-running SCM job's permit.
            static QUERIES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
            let permit = QUERIES.acquire().await.expect("static SCM semaphore");
            let name = service_name.to_owned();
            let status = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                query_service_process_status(&name)
            })
            .await
            .unwrap_or(ServiceProcessStatus::Indeterminate);
            (status, status.service_pid())
        },
        connect_named_pipe_with_retry(pipe_name, timeout),
        |pipe| win_pipe::named_pipe_server_pid(pipe.as_raw_handle()),
    )
    .await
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

    /// Authenticates a User Pipe connection according to its requested `PipeRole`.
    ///
    /// - `UserCompanion` / `UserCollab` / `UserFileData`: requires the caller's
    ///   impersonation token SID to match the active console user's logon SID.
    /// - `UserElevatedControl`: requires the caller to be in the active console
    ///   session AND hold an elevated local Administrator token (`CliPrivilegeTier::Admin`),
    ///   supporting both split-token admins and Over-the-Shoulder (OTS) UAC for
    ///   standard desktop users.
    pub(crate) fn authenticate_user_pipe_role(
        pipe: &NamedPipeServer,
        client: ValidatedPipeClient,
        role: PipeRole,
    ) -> Result<AuthenticatedCompanion, IpcError> {
        match role {
            PipeRole::UserElevatedControl => authenticate_elevated_control_sid(pipe, client),
            _ => authenticate_companion_sid(pipe, client),
        }
    }

    fn authenticate_elevated_control_sid(
        pipe: &NamedPipeServer,
        client: ValidatedPipeClient,
    ) -> Result<AuthenticatedCompanion, IpcError> {
        let (handle, sid) = active_elevated_admin_token(pipe.as_handle(), client)?;
        if classify_pipe_token(&handle, &sid, client.session_id, None)? != CliPrivilegeTier::Admin {
            return Err(IpcError::UnauthorizedClient(
                "elevated control role requires an elevated administrator token".into(),
            ));
        }
        let pipe = pipe.as_handle().try_clone_to_owned()?;
        let expected_sid = sid.clone();
        Ok(AuthenticatedCompanion {
            sid,
            request_privilege: Box::new(move |operator_sid| {
                let (handle, sid) = active_elevated_admin_token(pipe.as_handle(), client)?;
                if sid != expected_sid {
                    return Err(IpcError::UnauthorizedClient(
                        "elevated control request token SID changed".into(),
                    ));
                }
                let tier = classify_pipe_token(&handle, &sid, client.session_id, operator_sid)?;
                if tier != CliPrivilegeTier::Admin {
                    return Err(IpcError::UnauthorizedClient(
                        "elevated control caller is no longer an elevated administrator".into(),
                    ));
                }
                Ok(tier)
            }),
        })
    }

    fn active_elevated_admin_token(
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
        if normalize_console_session(unsafe { WTSGetActiveConsoleSessionId() }) != active {
            return Err(IpcError::UnauthorizedClient(
                "active console session changed during authentication".into(),
            ));
        }
        Ok((handle, sid))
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
        super::check_server_pid(expected_service_pid, named_pipe_server_pid(raw_handle)?)
    }

    pub(super) fn named_pipe_server_pid(raw_handle: RawHandle) -> Result<u32, IpcError> {
        let handle = HANDLE(raw_handle);
        let mut server_pid = 0u32;
        // SAFETY: `handle` is an open Named Pipe client handle.
        unsafe { GetNamedPipeServerProcessId(handle, &mut server_pid) }.map_err(|err| {
            IpcError::UnauthorizedClient(format!("GetNamedPipeServerProcessId failed: {err}"))
        })?;
        Ok(server_pid)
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
pub(crate) use win_pipe::authenticate_user_pipe_role;

#[cfg(windows)]
pub use win_pipe::{
    HardenedPipeListener, connect_authenticated_service_pipe_with_retry,
    connect_named_pipe_with_retry, create_hardened_named_pipe_server, open_named_pipe_client,
    validate_cli_pipe_client, validate_pipe_client_session, verify_named_pipe_server_pid,
};

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt as _;

    use super::*;

    #[tokio::test]
    async fn split_writes_match_contiguous_binary_records() {
        let body = vec![0x51; 64 * 1024];
        for len in [17, 41, 65] {
            let metadata = vec![0x37; len];
            let mut actual = Vec::new();
            let mut expected = Vec::new();
            let channel = BinaryChannelKind::VideoFrame;
            write_binary_parts_with_timeout(&mut actual, channel, &metadata, &body, WRITE_TIMEOUT)
                .await
                .unwrap();
            let mut payload = metadata;
            payload.extend_from_slice(&body);
            write_binary_frame(&mut expected, channel, &payload)
                .await
                .unwrap();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn ordered_codec_offer_and_path_observation_survive_ipc() {
        for message in [
            ControlMessage::StreamStartOffer {
                stream_id: 9,
                settings: StreamSettings::with_codec(Codec::Hevc),
                host_mute_enabled: true,
                candidates: vec![Codec::Hevc, Codec::H264],
            },
            ControlMessage::StreamObservation {
                stream_id: 9,
                path_generation: 3,
                sample_ms: 750,
                rtt_ms: Some(12),
                packet_loss_total: 21,
                delivered_total: 125,
                route: Some(MemberPathKind::Direct),
                path_id: Some(4),
                backlog_resets: 1,
            },
        ] {
            let bytes = serde_json::to_vec(&message).unwrap();
            assert_eq!(
                serde_json::from_slice::<ControlMessage>(&bytes).unwrap(),
                message
            );
        }
    }

    mod service_pipe {
        use std::{cell::RefCell, rc::Rc};

        use super::*;

        // The extra strong reference models ownership of the opened pipe.
        // A rejected connection must release it before the caller sees the error.
        async fn connect(
            statuses: &[Option<u32>],
            pipe: &Rc<u32>,
            expected_calls: &[&str],
        ) -> Result<(Rc<u32>, u32), ServicePipeConnectError<Option<u32>>> {
            let calls = RefCell::new(Vec::new());
            let mut statuses = statuses.iter().copied();
            let result = connect_verified_service_pipe_with(
                || {
                    calls.borrow_mut().push("scm");
                    let pid = statuses.next().unwrap();
                    std::future::ready((pid, pid))
                },
                async {
                    calls.borrow_mut().push("open");
                    Ok(Rc::clone(pipe))
                },
                |handle| {
                    calls.borrow_mut().push("kernel");
                    Ok(**handle)
                },
            )
            .await;
            assert_eq!(calls.into_inner(), expected_calls);
            if result.is_err() {
                assert_eq!(Rc::strong_count(pipe), 1);
            }
            result
        }

        #[tokio::test]
        async fn inactive_service_never_opens_pipe() {
            assert!(matches!(
                connect(&[None], &Rc::new(41), &["scm"]).await,
                Err(ServicePipeConnectError::NotRunning(None))
            ));
        }

        #[tokio::test]
        async fn wrong_kernel_pid_closes_pipe_before_second_scm_query() {
            let result = connect(&[Some(41)], &Rc::new(42), &["scm", "open", "kernel"]).await;
            assert!(matches!(
                result,
                Err(ServicePipeConnectError::Pipe(IpcError::UnauthorizedClient(message)))
                    if message == "pipe server PID mismatch: OS reported 42, expected SCM service PID 41"
            ));
        }

        #[tokio::test]
        async fn stopped_or_restarted_service_closes_authenticated_pipe() {
            for after in [None, Some(42)] {
                let result = connect(
                    &[Some(41), after],
                    &Rc::new(41),
                    &["scm", "open", "kernel", "scm"],
                )
                .await;
                assert!(matches!(
                    result,
                    Err(ServicePipeConnectError::Changed { expected_pid: 41, status })
                        if status == after
                ));
            }
        }

        #[tokio::test]
        async fn matching_pids_return_the_verified_handle_and_pid() {
            let pipe = Rc::new(41);
            let (verified, pid) = connect(
                &[Some(41), Some(41)],
                &pipe,
                &["scm", "open", "kernel", "scm"],
            )
            .await
            .unwrap();
            assert!(Rc::ptr_eq(&verified, &pipe));
            assert_eq!(pid, 41);
        }
    }

    #[test]
    fn local_api_stream_shares_the_service_registry_without_releasing_the_companion() {
        let registry = LeaseRegistry::new();
        let companion = ConnectionLeaseGuard::allocate(registry.clone());
        companion
            .try_acquire(LeaseKind::UserCompanion {
                pid: 1234,
                session_id: 1,
            })
            .unwrap();
        let streams = local_frame::LeaseRegistry(Arc::new(registry.clone()));
        let stream = local_frame::ConnectionLeaseGuard::allocate(streams);
        let stream_id = stream.connection_id();
        assert_ne!(stream_id, companion.connection_id());
        stream.acquire_stream().unwrap();
        assert_eq!(
            registry.leases_for_connection(stream_id),
            [LeaseKind::LocalApiStream { stream_id }]
        );
        assert_eq!(registry.total_lease_count(), 2);
        drop(stream);
        assert_eq!(registry.total_lease_count(), 1);
        assert_eq!(registry.active_user_companion(), Some((1234, 1)));
    }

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

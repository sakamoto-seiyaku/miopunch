//! Windows three-process host service architecture (ADR 0028).
//!
//! Pure-Rust configuration, versioned IPC framing, connection-scoped lease
//! registry, and deterministic console-session supervision compile and test
//! across all non-WASM targets. Windows OS adapters (SCM lifecycle, hardened
//! Named Pipes with SDDL and session verification, Session N `SYSTEM` agent
//! spawning, and `SendSAS`) live behind `#[cfg(windows)]`.

pub(crate) mod agent_bridge;
pub(crate) mod agent_protocol;
#[cfg(test)]
mod agent_tests;
pub(crate) mod agent_worker;
pub mod collab_bridge;
pub mod collab_clipboard;
#[cfg(any(windows, test))]
pub mod collab_drag;
pub mod collab_files;
pub mod collab_proto;
#[cfg(test)]
mod collab_tests;
pub mod config;
pub mod ipc;
pub mod leases;
mod media_mux;
#[cfg(windows)]
pub mod scm;
pub mod supervisor;
pub mod user_bridge;
pub mod user_protocol;
#[cfg(test)]
mod user_tests;

pub use agent_bridge::AgentBridgeHub;
pub use collab_bridge::{
    COLLAB_DEFAULT_RPC_TIMEOUT, COLLAB_TEARDOWN_BUDGET, CollabAttachment, CollabChunkPacket,
    CollabClient, CollabConn, CollabHub, CollabSubsystemHandler, IncomingCollabStream,
    OutgoingCollabStream,
};
pub use collab_clipboard::{
    ClipboardFileReader, CompanionPasteLease, CompanionRemoteClipboardBridge,
};
#[cfg(any(windows, test))]
pub use collab_drag::FILE_DRAG_UNAVAILABLE_ERROR;
pub use collab_files::{
    ERR_NO_INTERACTIVE_COMPANION, CompanionFileDataClient, CompanionFileStorageBackend,
    FileDataReader, FileDataReceiveStream, FileDataSendStream, FileDataWriter, FileStorageCall,
    LocalFsFileStorageBackend, ServiceFileDataHub,
};
pub use collab_proto::{
    CAP_CLIPBOARD_V1, CAP_FILE_DRAG_V1, CAP_FILE_TRANSFER_V1, COLLAB_CHUNK_HEADER_LEN,
    COLLAB_CHUNK_MAX_PAYLOAD, COLLAB_INBOX_QUEUE_CAP, COLLAB_INLINE_CLIPBOARD_LIMIT,
    COLLAB_MAX_INFLIGHT_RPCS, COLLAB_OUTBOUND_QUEUE_CAP, COLLAB_REPLENISH_THRESHOLD,
    COLLAB_WINDOW_CHUNKS, ClipboardChunkSubkind, ClipboardPayloadRef, CollabChunkHeader,
    CollabControl, CollabDragEntry, CollabDragFile, CollabDragSelection, FileChunkSubkind,
    FileDataControl, FileDataOfferEntry, FileDataStreamOpened,
};
pub(crate) use agent_bridge::{
    AgentDesktopHost, AgentDesktopStreamHost, ServiceSasDispatcher, run_companion_pid_sync,
};
#[cfg(any(windows, test))]
pub(crate) use agent_bridge::run_stream_suspension_coordinator;
#[cfg(windows)]
pub(crate) use agent_bridge::ServiceClientCoordinator;
pub(crate) use agent_protocol::{
    AgentCursorUpdate, AgentInputPacket, P1_INPUT_CAPACITY, P2_AUDIO_CAPACITY, P3_VIDEO_CAPACITY,
    PriorityEgressMetrics, PriorityEgressRx, PriorityEgressTx, StreamInputWireEvent,
    priority_egress_channel,
};
pub(crate) use agent_worker::{
    AgentBackend, AgentBridgeConfig, AgentDesktopEvents, AgentDesktopSnapshot, AgentStreamHandle,
    AgentStreamStartRequest, run_agent_bridge_session,
};
#[cfg(windows)]
pub(crate) use agent_worker::WindowsAgentBackend;
pub(crate) use media_mux::{AgentAudioFrame, AgentVideoFrame};
pub use config::{
    DEFAULT_DATA_SUBDIR, DEFAULT_PROGRAM_DATA_FALLBACK, DEFAULT_SERVICE_NAME, ServiceConfig,
    ServiceMode, sanitize_pipe_component, strip_verbatim_prefix, validate_production_install_path,
    validate_service_name,
};
pub use ipc::{
    AGENT_PIPE_SDDL, AgentReleaseKind, BinaryChannelKind, BinaryFrame, ConnectionServeConfig,
    ControlMessage, FILE_CREATE_PIPE_INSTANCE_BIT, FRAME_HEADER_BYTES, FRAME_MAGIC, FrameKind,
    FrameReader, HANDSHAKE_TIMEOUT, IPC_VERSION, IpcError, IpcFrame, MAX_FRAME_BYTES, PipeRole,
    USER_COMPANION_IU_ACCESS_MASK, USER_COMPANION_PIPE_SDDL, ValidatedPipeClient, WRITE_TIMEOUT,
    check_pipe_client_session, complete_agent_server_handshake, read_control, read_frame,
    read_raw_frame, serve_ipc_connection, write_control, write_control_with_timeout, write_frame,
    write_frame_with_timeout, write_raw_frame,
};
#[cfg(windows)]
pub use ipc::{
    HardenedPipeListener, connect_named_pipe_with_retry, create_hardened_named_pipe_server,
    open_named_pipe_client, validate_pipe_client_session,
};
pub use leases::{ConnectionId, ConnectionLeaseGuard, LeaseKind, LeaseRegistry};
#[cfg(windows)]
pub use scm::{
    ServiceStatusReporter, SpawnedAgentProcess, install_service, run_desktop_agent,
    run_host_service, run_service_dispatcher, send_sas_as_service, spawn_desktop_agent_in_session,
    uninstall_service,
};
pub use supervisor::{
    BACKOFF_RESET_UPTIME, NO_CONSOLE_SESSION, RESTART_BACKOFF_SCHEDULE, SessionSupervisor,
    SupervisorCommand, SupervisorEvent, normalize_console_session,
};

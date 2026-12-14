use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{
    NetworkId, NodeId,
    links::{LinkThroughputMode, MemberPathKind},
};

/// Diagnostic log from this host service run. An export can remain available
/// after the writer fails.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct LinkLogStatusDto {
    /// Source file available for redacted export at the time of this read.
    pub readable_path: Option<PathBuf>,
    pub writer: LinkLogWriterState,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LinkLogWriterState {
    /// There is no writer for this run.
    #[default]
    Inactive,
    Recording,
    /// A writer finished without an error.
    Stopped,
    Failed {
        error: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemberLinksDto {
    pub network: NetworkId,
    pub peers: Vec<MemberLinkDto>,
    pub member_data_relay_enabled: bool,
    pub member_data_relay_available: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemberLinkDto {
    pub peer: NodeId,
    pub display_name: Option<String>,
    pub session: Option<MemberLinkSessionDto>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemberLinkSessionDto {
    pub id: Option<String>,
    pub paths: Vec<MemberLinkPathDto>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemberLinkPathDto {
    pub id: String,
    pub kind: MemberPathKind,
    pub selected: bool,
    pub address_scope: Option<String>,
    pub relay_via: Option<NodeId>,
    pub rtt_us: Option<u64>,
    pub lost_packets: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MemberPingStageDto {
    Ready,
    Connect,
    OpenStream,
    Send,
    Response,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemberPingFailureDto {
    pub stage: MemberPingStageDto,
    pub reason: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemberPingDto {
    pub request_id: usize,
    pub network: NetworkId,
    pub session_id: Option<String>,
    pub total_time_us: u64,
    pub response_time_us: Option<u64>,
    pub failure: Option<MemberPingFailureDto>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkThroughputFailureDto {
    Busy,
    NotConnected,
    TcpUnreachable,
    PeerUnavailable,
    TimedOut,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkThroughputStopReasonDto {
    ManualStop,
    SafetyCapReached,
    Completed,
    Failed,
}

/// Receiver bytes and rates belong to the run. Only a member channel observes
/// QUIC, and its counters cover the shared session, not individual streams.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case")]
pub enum ThroughputObservation {
    RawTcp,
    MemberChannel {
        path_kind: Option<MemberPathKind>,
        /// Selected path, only after an ACK.
        rtt_us: Option<u64>,
        lost_packets_delta: Option<u64>,
        congestion_events_delta: Option<u64>,
        path_switches: u32,
        /// Current gauge on the selected path.
        current_consecutive_pto: Option<u32>,
        /// Highest gauge observed across session paths during this run.
        peak_consecutive_pto: Option<u32>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ThroughputSampleDto {
    pub mode: LinkThroughputMode,
    pub streams: u8,
    pub elapsed_ms: u64,
    pub interval_ms: u64,
    pub interval_bytes: u64,
    pub total_bytes: u64,
    pub mb_per_sec: f64,
    pub mbps: f64,
    pub avg_mb_per_sec: f64,
    pub avg_mbps: f64,
    pub observation: ThroughputObservation,
}

/// Source of the reported receiver counters, independent of stop and failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThroughputProvenance {
    NoSample,
    LastTick,
    ConfirmedSummary,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ThroughputResultDto {
    pub provenance: ThroughputProvenance,
    pub mode: LinkThroughputMode,
    pub streams: u8,
    pub bytes: u64,
    pub elapsed_ms: u64,
    pub mb_per_sec: f64,
    pub mbps: f64,
    pub observation: Option<ThroughputObservation>,
    pub stop_reason: LinkThroughputStopReasonDto,
    pub failure: Option<LinkThroughputFailureDto>,
    pub detail: Option<String>,
}

use serde::{Deserialize, Serialize};

use crate::{
    NetworkId, NodeId,
    links::{LinkThroughputMode, MemberPathKind},
};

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
    pub path_kind: Option<MemberPathKind>,
    pub rtt_us: Option<u64>,
    pub lost_packets_delta: u64,
    pub path_switches: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ThroughputResultDto {
    pub mode: LinkThroughputMode,
    pub streams: u8,
    pub bytes: u64,
    pub elapsed_ms: u64,
    pub mb_per_sec: f64,
    pub mbps: f64,
    pub path_kind: Option<MemberPathKind>,
    pub rtt_us: Option<u64>,
    pub lost_packets_delta: u64,
    pub path_switches: u32,
    pub stop_reason: LinkThroughputStopReasonDto,
    pub failure: Option<LinkThroughputFailureDto>,
    pub detail: Option<String>,
}

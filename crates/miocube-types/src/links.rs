use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkThroughputMode {
    Channel1,
    Channel4,
    RawTcp1,
    RawTcp4,
}

impl LinkThroughputMode {
    /// Number of committed data streams. A provisional raw TCP candidate
    /// (including an authenticated probe) does not count towards this total.
    pub fn streams(self) -> u8 {
        match self {
            Self::Channel1 | Self::RawTcp1 => 1,
            Self::Channel4 | Self::RawTcp4 => 4,
        }
    }

    pub fn is_raw_tcp(self) -> bool {
        matches!(self, Self::RawTcp1 | Self::RawTcp4)
    }

    pub fn is_channel(self) -> bool {
        matches!(self, Self::Channel1 | Self::Channel4)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Channel1 => "channel-1",
            Self::Channel4 => "channel-4",
            Self::RawTcp1 => "raw-tcp-1",
            Self::RawTcp4 => "raw-tcp-4",
        }
    }
}

/// Kind of data carrier observed on a member session.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemberPathKind {
    Direct,
    Relay,
}

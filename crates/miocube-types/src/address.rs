use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

use crate::NodeId;

/// Address hints supplied by the caller of a host command. The native host
/// interprets relay URLs and transport-specific data when it opens a connection.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EndpointAddress {
    pub id: NodeId,
    pub addrs: Vec<AddressHint>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum AddressHint {
    Relay(String),
    Ip(SocketAddr),
    Custom { id: u64, data: Vec<u8> },
}

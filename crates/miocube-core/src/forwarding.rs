//! Shared bounded TCP byte-stream and UDP datagram forwarding wire contract.
use crate::{
    data_stream::DataStream,
    service_policy::{Service, ServiceAccess},
};
use p2panda_core::VerifyingKey;
use serde::{Deserialize, Serialize};
use std::{io, net::SocketAddr};

pub const TCP_ALPN: &[u8] = b"miopunch/tcp-forward/1";
pub const UDP_ALPN: &[u8] = b"miopunch/udp-forward/1";
pub const MAX_DATAGRAM: usize = 65507;
pub const MAX_EXCHANGE: usize = 60 * 1024;

/// Recovery policy for reliable channels; transport windows belong to QUIC.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChannelPolicy {
    pub recovery_ms: u64,
}
impl Default for ChannelPolicy {
    fn default() -> Self {
        Self {
            recovery_ms: 60_000,
        }
    }
}
impl ChannelPolicy {
    pub(crate) fn validate(&self) -> io::Result<()> {
        if self.recovery_ms == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid business channel limits",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    Tcp,
    Udp,
}
impl Protocol {
    pub fn service(self) -> Service {
        match self {
            Self::Tcp => Service::TcpForward,
            Self::Udp => Service::UdpForward,
        }
    }
    pub fn alpn(self) -> &'static [u8] {
        match self {
            Self::Tcp => TCP_ALPN,
            Self::Udp => UDP_ALPN,
        }
    }
    pub fn from_alpn(alpn: &[u8]) -> Option<Self> {
        match alpn {
            TCP_ALPN => Some(Self::Tcp),
            UDP_ALPN => Some(Self::Udp),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelOrigin {
    pub connection: [u8; 32],
    pub stream: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelRequest {
    pub origin: ChannelOrigin,
    pub id: String,
    pub resume: bool,
    #[serde(default)]
    pub generation: u64,
}

/// Opening result is independent of which carrier currently owns the IO.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelReady {
    Connected { attached: bool },
    Ended,
    OpenOutcomeUnknown,
    Busy,
    Rejected,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Open {
    pub target: SocketAddr,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<ChannelRequest>,
}
/// Only an exchange can finish its response after the caller's request EOF:
/// the caller keeps its write half open until it has read the required reply.
#[derive(Copy, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TcpMode {
    #[default]
    Stream,
    Exchange,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberTcpOpen {
    pub target: SocketAddr,
    pub channel: ChannelRequest,
    #[serde(default)]
    pub mode: TcpMode,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ready {
    pub connected: bool,
}

/// Admission can support either direction. Only the actual provider authorizes
/// target effects; a consumer need not enable its own unrelated provider.
pub fn peer_permitted(access: &ServiceAccess, peer: VerifyingKey, protocol: Protocol) -> bool {
    access.can_contact_service(protocol.service(), peer)
}

pub async fn open(
    connection: &iroh::endpoint::Connection,
    target: SocketAddr,
) -> io::Result<DataStream> {
    open_on_stream(DataStream::open(connection).await?, target).await
}

pub async fn open_on_stream(mut stream: DataStream, target: SocketAddr) -> io::Result<DataStream> {
    stream
        .write_control(&Open {
            target,
            channel: None,
        })
        .await?;
    if !stream.read_control::<Ready>().await?.connected {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "forward target unavailable",
        ));
    }
    Ok(stream)
}

/// A bounded one-request/one-response operation useful in a browser, which
/// cannot create a general host listener. TCP callers choose a response length;
/// UDP retains one whole datagram, including an empty datagram.
pub async fn exchange(
    mut stream: DataStream,
    protocol: Protocol,
    payload: &[u8],
    response_bytes: usize,
) -> io::Result<Vec<u8>> {
    if payload.len() > MAX_EXCHANGE || response_bytes > MAX_EXCHANGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "exchange too large",
        ));
    }
    stream.write_chunk(payload).await?;
    let mut response = Vec::new();
    if protocol == Protocol::Tcp && response_bytes == 0 {
        return Ok(response);
    }
    loop {
        let bytes = stream.read_chunk().await?;
        if protocol == Protocol::Udp && bytes.len() > MAX_EXCHANGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "response too large",
            ));
        }
        if protocol == Protocol::Tcp {
            let remaining = response_bytes - response.len();
            response.extend_from_slice(&bytes[..bytes.len().min(remaining)]);
        } else {
            response.extend(bytes);
        }
        if protocol == Protocol::Udp || response.len() >= response_bytes {
            break;
        }
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn tcp_exchange_handles_zero_and_truncates_the_last_chunk() {
        let (stream, _request, _response) = DataStream::local(128);
        let empty = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            exchange(stream, Protocol::Tcp, b"request", 0),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(empty.is_empty());

        let (stream, _request, mut response) = DataStream::local(128);
        response.write_all(&6u32.to_be_bytes()).await.unwrap();
        response.write_all(b"abcdef").await.unwrap();
        assert_eq!(
            exchange(stream, Protocol::Tcp, b"request", 3)
                .await
                .unwrap(),
            b"abc"
        );
    }
}

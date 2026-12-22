//! Definitions and utilities to interact with a NAT-PMP server.

use std::{
    net::Ipv4Addr,
    num::{NonZeroU16, NonZeroU32},
    time::Duration,
};

use n0_error::{e, stack_error};
use netwatch::UdpSocket;
use tracing::{debug, trace};

use self::protocol::{MapProtocol, Request, Response};
use crate::{Protocol, defaults::NAT_PMP_RECV_TIMEOUT as RECV_TIMEOUT};

mod protocol;

/// Recommended lifetime is 2 hours. See [RFC 6886 Requesting a
/// Mapping](https://datatracker.ietf.org/doc/html/rfc6886#section-3.3).
const MAPPING_REQUESTED_LIFETIME_SECONDS: u32 = 60 * 60 * 2;

/// A mapping successfully registered with a NAT-PMP server.
#[derive(Debug)]
pub struct Mapping {
    /// Transport of the allocated lease; TCP and UDP are distinct owners even
    /// when their private and public port numbers are identical.
    protocol: MapProtocol,
    /// Local ip used to create this mapping.
    local_ip: Ipv4Addr,
    /// Local port used to create this mapping.
    local_port: NonZeroU16,
    /// Gateway address used to registered this mapping.
    gateway: Ipv4Addr,
    /// External port of the mapping.
    external_port: NonZeroU16,
    /// External address of the mapping.
    external_addr: Ipv4Addr,
    /// Allowed time for this mapping as informed by the server.
    lifetime_seconds: NonZeroU32,
}

#[allow(missing_docs)]
#[stack_error(derive, add_meta, from_sources)]
#[non_exhaustive]
pub enum Error {
    #[error("server returned unexpected response for mapping request")]
    UnexpectedServerResponse {},
    #[error("received 0 port from server as external port")]
    ZeroExternalPort {},
    #[error("server returned a zero mapping lifetime")]
    ZeroLifetime {},
    #[error("server returned an invalid external IPv4 address")]
    InvalidExternalIp {},
    #[error(transparent)]
    Io {
        #[error(std_err)]
        source: std::io::Error,
    },
    #[error(transparent)]
    Protocol { source: protocol::Error },
}

impl super::mapping::PortMapped for Mapping {
    fn external(&self) -> (Ipv4Addr, NonZeroU16) {
        (self.external_addr, self.external_port)
    }

    fn half_lifetime(&self) -> Duration {
        Duration::from_secs(u64::from(self.lifetime_seconds.get())) / 2
    }
}

#[cfg(test)]
impl Mapping {
    pub(crate) fn test_fake(
        external_addr: Ipv4Addr,
        external_port: NonZeroU16,
        local_ip: Ipv4Addr,
        local_port: NonZeroU16,
        gateway: Ipv4Addr,
    ) -> Self {
        Self {
            protocol: MapProtocol::Udp,
            local_ip,
            local_port,
            gateway,
            external_port,
            external_addr,
            lifetime_seconds: NonZeroU32::new(7200).unwrap(),
        }
    }
}

/// Cleanup responsibility starts when the gateway acknowledges allocation,
/// before the separate public-address query can fail or be cancelled.
#[derive(Debug)]
struct PendingAllocation {
    local_ip: Ipv4Addr,
    local_port: NonZeroU16,
    gateway: Ipv4Addr,
    protocol: MapProtocol,
    armed: bool,
}

impl Drop for PendingAllocation {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // Cancellation cannot await. Send only the acknowledged allocation's
        // deletion with a nonblocking socket; an unreachable gateway keeps
        // the bounded lease instead of blocking endpoint shutdown.
        let result = (|| -> std::io::Result<()> {
            let socket = std::net::UdpSocket::bind((self.local_ip, 0))?;
            socket.set_nonblocking(true)?;
            let request = Request::Mapping {
                proto: self.protocol,
                local_port: self.local_port.into(),
                external_port: 0,
                lifetime_seconds: 0,
            };
            socket.send_to(&request.encode(), (self.gateway, protocol::SERVER_PORT))?;
            Ok(())
        })();
        if let Err(error) = result {
            debug!("failed to release pending NAT-PMP allocation: {error}");
        }
    }
}

fn mapping_response(
    response: Response,
    protocol: MapProtocol,
    local_port: NonZeroU16,
) -> Result<(u16, NonZeroU32), Error> {
    match response {
        Response::PortMap {
            proto,
            private_port,
            external_port,
            lifetime_seconds,
            ..
        } if private_port == local_port.get() && proto == protocol => {
            let lifetime =
                NonZeroU32::new(lifetime_seconds).ok_or_else(|| e!(Error::ZeroLifetime))?;
            Ok((external_port, lifetime))
        }
        _ => Err(e!(Error::UnexpectedServerResponse)),
    }
}

impl Mapping {
    /// Attempt to register a new mapping with the NAT-PMP server on the provided gateway.
    pub async fn new(
        protocol: Protocol,
        local_ip: Ipv4Addr,
        local_port: NonZeroU16,
        gateway: Ipv4Addr,
        external_port: Option<NonZeroU16>,
    ) -> Result<Self, Error> {
        // create the socket and send the request
        let socket = UdpSocket::bind_full((local_ip, 0))?;
        socket.connect((gateway, protocol::SERVER_PORT).into())?;

        let proto = match protocol {
            Protocol::Udp => MapProtocol::Udp,
            Protocol::Tcp => MapProtocol::Tcp,
        };
        let req = Request::Mapping {
            proto,
            local_port: local_port.into(),
            external_port: external_port.map(Into::into).unwrap_or_default(),
            lifetime_seconds: MAPPING_REQUESTED_LIFETIME_SECONDS,
        };

        socket.send(&req.encode()).await?;

        // wait for the response and decode it
        let mut buffer = vec![0; Response::MAX_SIZE];
        let read = tokio::time::timeout(RECV_TIMEOUT, socket.recv(&mut buffer))
            .await
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "read timeout".to_string())
            })??;
        let response = Response::decode(&buffer[..read])?;

        let (external_port, lifetime_seconds) = mapping_response(response, proto, local_port)?;

        let mut allocation = PendingAllocation {
            local_ip,
            local_port,
            gateway,
            protocol: proto,
            armed: true,
        };

        let external_port = external_port
            .try_into()
            .map_err(|_| e!(Error::ZeroExternalPort))?;

        // now send the second request to get the external address
        let req = Request::ExternalAddress;
        socket.send(&req.encode()).await?;

        // wait for the response and decode it
        let mut buffer = vec![0; Response::MAX_SIZE];
        let read = tokio::time::timeout(RECV_TIMEOUT, socket.recv(&mut buffer))
            .await
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "read timeout".to_string())
            })??;
        let response = Response::decode(&buffer[..read])?;

        let external_addr = match response {
            Response::PublicAddress {
                epoch_time: _,
                public_ip,
            } => public_ip,
            _ => return Err(e!(Error::UnexpectedServerResponse)),
        };
        if !crate::is_valid_external_ipv4(external_addr) {
            return Err(e!(Error::InvalidExternalIp));
        }

        allocation.armed = false; // transfer cleanup responsibility to Mapping
        Ok(Mapping {
            protocol: proto,
            external_port,
            external_addr,
            lifetime_seconds,
            local_ip,
            local_port,
            gateway,
        })
    }

    /// Releases the mapping.
    pub(crate) async fn release(self) -> Result<(), Error> {
        // A client requests explicit deletion of a mapping by sending a message to the NAT gateway
        // requesting the mapping, with the Requested Lifetime in Seconds set to zero. The
        // Suggested External Port MUST be set to zero by the client on sending

        let Mapping {
            protocol,
            local_ip,
            local_port,
            gateway,
            ..
        } = self;

        // create the socket and send the request
        let socket = UdpSocket::bind_full((local_ip, 0))?;
        socket.connect((gateway, protocol::SERVER_PORT).into())?;

        let req = Request::Mapping {
            proto: protocol,
            local_port: local_port.into(),
            external_port: 0,
            lifetime_seconds: 0,
        };

        socket.send(&req.encode()).await?;

        // mapping deletion is a notification, no point in waiting for the response
        Ok(())
    }
}

/// Probes the local gateway for NAT-PMP support.
pub async fn probe_available(local_ip: Ipv4Addr, gateway: Ipv4Addr) -> bool {
    match probe_available_fallible(local_ip, gateway).await {
        Ok(response) => {
            trace!("probe response: {response:?}");
            match response {
                Response::PublicAddress { .. } => true,
                _ => {
                    debug!("server returned an unexpected response type for probe");
                    // missbehaving server is not useful
                    false
                }
            }
        }
        Err(e) => {
            debug!("probe failed: {e}");
            false
        }
    }
}

async fn probe_available_fallible(
    local_ip: Ipv4Addr,
    gateway: Ipv4Addr,
) -> Result<Response, Error> {
    // create the socket and send the request
    let socket = UdpSocket::bind_full((local_ip, 0))?;
    socket.connect((gateway, protocol::SERVER_PORT).into())?;
    let req = Request::ExternalAddress;
    socket.send(&req.encode()).await?;

    // wait for the response and decode it
    let mut buffer = vec![0; Response::MAX_SIZE];
    let read = tokio::time::timeout(RECV_TIMEOUT, socket.recv(&mut buffer))
        .await
        .map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::TimedOut, "read timeout".to_string())
        })??;
    let response = Response::decode(&buffer[..read])?;

    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mapping::PortMapped;

    fn response(lifetime_seconds: u32) -> Response {
        Response::PortMap {
            proto: MapProtocol::Udp,
            epoch_time: 0,
            private_port: 12345,
            external_port: 54321,
            lifetime_seconds,
        }
    }

    #[test]
    fn zero_lifetime_does_not_confirm_a_mapping() {
        let port = NonZeroU16::new(12345).unwrap();
        let err = mapping_response(response(0), MapProtocol::Udp, port).unwrap_err();
        assert!(
            err.to_string()
                .contains("server returned a zero mapping lifetime")
        );
    }

    #[test]
    fn one_second_lease_renews_after_half_a_second() {
        let local_port = NonZeroU16::new(12345).unwrap();
        let (external_port, lifetime_seconds) =
            mapping_response(response(1), MapProtocol::Udp, local_port).unwrap();
        let mapping = Mapping {
            protocol: MapProtocol::Udp,
            local_ip: Ipv4Addr::LOCALHOST,
            local_port,
            gateway: Ipv4Addr::LOCALHOST,
            external_port: NonZeroU16::new(external_port).unwrap(),
            external_addr: Ipv4Addr::new(192, 0, 2, 1),
            lifetime_seconds,
        };
        assert_eq!(mapping.half_lifetime(), Duration::from_millis(500));
    }
}

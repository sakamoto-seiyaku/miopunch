//! Local interface identity for mapping-sensitive transport work.
use std::{io, net::SocketAddr};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct BindingScope {
    interface: String,
    ipv6: bool,
    tcp: bool,
}
impl BindingScope {
    pub(crate) fn is_tcp(&self) -> bool {
        self.tcp
    }
    pub(crate) fn is_ipv6(&self) -> bool {
        self.ipv6
    }
    pub(crate) fn route_binding(
        binding: SocketAddr,
        destination: SocketAddr,
    ) -> io::Result<SocketAddr> {
        let source = if !binding.ip().is_unspecified() {
            binding
        } else {
            // UDP connect selects a route without transmitting or creating a mapping.
            let socket = std::net::UdpSocket::bind(SocketAddr::new(binding.ip(), 0))?;
            socket.connect(destination)?;
            let mut source = socket.local_addr()?;
            source.set_port(binding.port());
            source
        };
        if netwatch::interfaces::is_link_local_ipv6_route_mismatch(source.ip(), destination.ip()) {
            return Err(io::Error::new(
                io::ErrorKind::NetworkUnreachable,
                "link-local IPv6 source cannot route to non-link-local destination",
            ));
        }
        Ok(source)
    }
    pub(crate) fn for_binding(
        binding: SocketAddr,
        tcp: bool,
        interfaces: &netwatch::interfaces::State,
    ) -> io::Result<Self> {
        let interface = if binding.ip().is_unspecified() {
            None
        } else {
            interfaces
                .interfaces
                .iter()
                .find(|(_, interface)| {
                    interface.addrs().any(|addr| {
                        addr.addr() == binding.ip()
                            || (binding.ip().is_loopback()
                                && addr.addr().is_loopback()
                                && matches!((&addr, binding.ip()),
                                    (netwatch::interfaces::IpNet::V4(net), std::net::IpAddr::V4(ip))
                                        if net.contains(&ip)))
                    })
                })
                .map(|(name, _)| name.clone())
        }
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "punching binding has no current local interface",
            )
        })?;
        Ok(Self {
            interface,
            ipv6: binding.is_ipv6(),
            tcp,
        })
    }
}

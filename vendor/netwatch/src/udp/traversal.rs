//! Per-datagram traversal sends on the existing UDP socket.

use std::{
    io,
    net::{IpAddr, SocketAddr},
    task::{Context, Poll},
};

use noq_udp::Transmit;
use tokio::io::Interest;

use super::UdpSocket;

impl UdpSocket {
    /// Test-only emulation of unsupported per-packet TTL metadata.
    #[cfg(feature = "miopunch-test-hooks")]
    pub fn test_force_ttl_unavailable(&self) {
        self.ttl_unavailable
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Send one IPv4 traversal datagram with a per-packet TTL. The socket's
    /// default TTL is never changed. Returns whether TTL had to degrade.
    pub fn poll_send_datagram(
        &self,
        cx: &mut Context<'_>,
        remote: SocketAddr,
        data: &[u8],
        ttl: u8,
    ) -> Poll<io::Result<bool>> {
        self.poll_send_datagram_from(cx, remote, data, ttl, None)
    }

    /// A per-datagram TTL and real source IP on this exact physical socket.
    /// Source selection remains in the normal Noq UDP path when TTL degrades.
    pub fn poll_send_datagram_from(
        &self,
        cx: &mut Context<'_>,
        remote: SocketAddr,
        data: &[u8],
        ttl: u8,
        source: Option<IpAddr>,
    ) -> Poll<io::Result<bool>> {
        if let Err(error) = validate_source_family(remote, source) {
            return Poll::Ready(Err(error));
        }
        loop {
            self.maybe_rebind()?;
            let guard = std::task::ready!(self.poll_read_socket(&self.send_waker, cx));
            let (socket, state) = guard.try_get_connected()?;
            std::task::ready!(socket.poll_send_ready(cx))?;
            let result = socket.try_io(Interest::WRITABLE, || {
                #[cfg(all(
                    feature = "miopunch-test-hooks",
                    any(target_os = "linux", target_os = "android")
                ))]
                let ttl_supported = !self
                    .ttl_unavailable
                    .load(std::sync::atomic::Ordering::Acquire);
                #[cfg(all(
                    not(feature = "miopunch-test-hooks"),
                    any(target_os = "linux", target_os = "android")
                ))]
                let ttl_supported = true;
                #[cfg(any(target_os = "linux", target_os = "android"))]
                if ttl_supported && ttl > 0 {
                    match send_with_ttl(socket, remote, data, ttl, source) {
                        Ok(()) => return Ok(false),
                        Err(e)
                            if matches!(
                                e.raw_os_error(),
                                Some(libc::EINVAL | libc::ENOPROTOOPT | libc::EOPNOTSUPP)
                            ) => {}
                        Err(e) => return Err(e),
                    }
                }
                // Preserve upstream's best-effort behavior for the degraded send.
                #[allow(deprecated)]
                let result = state.send(
                    socket.into(),
                    &Transmit {
                        destination: remote,
                        ecn: None,
                        contents: data,
                        segment_size: None,
                        src_ip: source,
                    },
                );
                result.map(|_| ttl > 0)
            });
            match result {
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                other => return Poll::Ready(other),
            }
        }
    }
}

fn validate_source_family(remote: SocketAddr, source: Option<IpAddr>) -> io::Result<()> {
    if let Some(source) = source
        && source.is_ipv4() != remote.is_ipv4()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "traversal source IP family does not match destination address family",
        ));
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn send_with_ttl(
    socket: &tokio::net::UdpSocket,
    remote: SocketAddr,
    data: &[u8],
    ttl: u8,
    source: Option<IpAddr>,
) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    validate_source_family(remote, source)?;
    let address = socket2::SockAddr::from(remote);
    let mut iov = libc::iovec {
        iov_base: data.as_ptr().cast_mut().cast(),
        iov_len: data.len(),
    };
    // Native alignment and room for TTL plus optional IP_PKTINFO. Both apply
    // only to this datagram, never to other Connections sharing the socket.
    let mut control: [libc::cmsghdr; 4] = unsafe { std::mem::zeroed() };
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_name = address.as_ptr().cast_mut().cast();
    message.msg_namelen = address.len();
    message.msg_iov = &mut iov;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    // SAFETY: the aligned control buffer outlives sendmsg and holds a cmsghdr
    // plus a c_int; all other pointers reference live address/payload buffers.
    unsafe {
        let ttl_space = libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as _) as usize;
        message.msg_controllen = ttl_space
            + source.map_or(0, |_| {
                libc::CMSG_SPACE(if remote.is_ipv6() {
                    std::mem::size_of::<libc::in6_pktinfo>()
                } else {
                    std::mem::size_of::<libc::in_pktinfo>()
                } as _) as usize
            });
        let header = libc::CMSG_FIRSTHDR(&message);
        (*header).cmsg_level = if remote.is_ipv6() {
            libc::IPPROTO_IPV6
        } else {
            libc::IPPROTO_IP
        };
        (*header).cmsg_type = if remote.is_ipv6() {
            libc::IPV6_HOPLIMIT
        } else {
            libc::IP_TTL
        };
        (*header).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as _) as _;
        std::ptr::write(libc::CMSG_DATA(header).cast::<libc::c_int>(), ttl.into());
        if let Some(source) = source {
            let header = libc::CMSG_NXTHDR(&message, header);
            if let IpAddr::V6(source) = source {
                (*header).cmsg_level = libc::IPPROTO_IPV6;
                (*header).cmsg_type = libc::IPV6_PKTINFO;
                (*header).cmsg_len =
                    libc::CMSG_LEN(std::mem::size_of::<libc::in6_pktinfo>() as _) as _;
                std::ptr::write(
                    libc::CMSG_DATA(header).cast::<libc::in6_pktinfo>(),
                    libc::in6_pktinfo {
                        ipi6_addr: libc::in6_addr {
                            s6_addr: source.octets(),
                        },
                        ipi6_ifindex: if let SocketAddr::V6(remote) = remote {
                            remote.scope_id() as _
                        } else {
                            0
                        },
                    },
                );
            } else if let IpAddr::V4(source) = source {
                (*header).cmsg_level = libc::IPPROTO_IP;
                (*header).cmsg_type = libc::IP_PKTINFO;
                (*header).cmsg_len =
                    libc::CMSG_LEN(std::mem::size_of::<libc::in_pktinfo>() as _) as _;
                std::ptr::write(
                    libc::CMSG_DATA(header).cast::<libc::in_pktinfo>(),
                    libc::in_pktinfo {
                        ipi_ifindex: 0,
                        ipi_spec_dst: libc::in_addr {
                            s_addr: u32::from_ne_bytes(source.octets()),
                        },
                        ipi_addr: libc::in_addr { s_addr: 0 },
                    },
                );
            }
        }
        loop {
            let result = libc::sendmsg(socket.as_raw_fd(), &message, libc::MSG_DONTWAIT);
            if result >= 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::poll_fn,
        net::{Ipv4Addr, Ipv6Addr},
    };

    use super::*;

    #[tokio::test]
    async fn poll_send_datagram_from_rejects_mismatched_source_and_destination_families() {
        let socket = UdpSocket::bind_local_v4(0).expect("bind local ipv4 udp socket");
        let v4_remote = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);
        let v6_remote = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 9);

        for ttl in [0u8, 4u8] {
            let err = poll_fn(|cx| {
                socket.poll_send_datagram_from(
                    cx,
                    v4_remote,
                    b"probe",
                    ttl,
                    Some(IpAddr::V6(Ipv6Addr::LOCALHOST)),
                )
            })
            .await
            .expect_err("ipv4 remote with ipv6 source must fail");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

            let err = poll_fn(|cx| {
                socket.poll_send_datagram_from(
                    cx,
                    v6_remote,
                    b"probe",
                    ttl,
                    Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                )
            })
            .await
            .expect_err("ipv6 remote with ipv4 source must fail");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
    }
}

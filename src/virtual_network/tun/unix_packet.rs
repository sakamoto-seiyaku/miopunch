use std::{io, os::fd::OwnedFd};

use miocube_core::virtual_network::{fragment::SINGLE_HEADER, packet::VN_MTU};

/// One readv consumes exactly one TUN packet. Keep the full-size overflow
/// buffer on the driver; normal packets leave in their own MTU-sized Vec.
pub(super) fn read(fd: &OwnedFd, overflow: &mut [u8]) -> io::Result<Vec<u8>> {
    let mtu = usize::from(VN_MTU);
    let mut packet = Vec::with_capacity(mtu + SINGLE_HEADER);
    packet.resize(mtu, 0);
    let n = rustix::io::readv(
        fd,
        &mut [
            io::IoSliceMut::new(&mut packet),
            io::IoSliceMut::new(&mut overflow[mtu..]),
        ],
    )?;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "TUN returned EOF",
        ));
    }
    if n > mtu {
        packet.extend_from_slice(&overflow[mtu..n]);
    } else {
        packet.truncate(n);
    }
    Ok(packet)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixDatagram;

    #[test]
    fn overflow_preserves_packet_boundaries_and_full_length() {
        let (tx, rx) = UnixDatagram::pair().unwrap();
        let fd = OwnedFd::from(rx);
        let mut overflow = vec![0; usize::from(u16::MAX) + 40];
        for size in [1280, 1281, overflow.len(), 17] {
            let bytes: Vec<_> = (0..size).map(|i| i as u8).collect();
            tx.send(&bytes).unwrap();
            assert_eq!(read(&fd, &mut overflow).unwrap(), bytes);
        }
    }
}

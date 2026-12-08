//! Carrier identifiers and the pure TCP carrier address codec.
use iroh_base::CustomAddr;
use std::{
    io,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
};

pub const TCP_DATA_TRANSPORT_ID: u64 = 0x6d696f746370;
pub const MEMBER_DATA_TRANSPORT_ID: u64 = 0x6d696f646174;
pub const MEMBER_SIGNALING_TRANSPORT_ID: u64 = 0x6d696f6d656d;

pub fn tcp_address(addr: SocketAddr) -> CustomAddr {
    CustomAddr::from_parts(TCP_DATA_TRANSPORT_ID, &encode(addr))
}

pub fn encode(addr: SocketAddr) -> Vec<u8> {
    let mut bytes = match addr {
        SocketAddr::V4(addr) => addr.ip().octets().to_vec(),
        SocketAddr::V6(addr) => addr.ip().octets().to_vec(),
    };
    bytes.extend(addr.port().to_be_bytes());
    bytes
}

pub fn decode(bytes: &[u8]) -> io::Result<SocketAddr> {
    let addr = match bytes.len() {
        6 => SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::from(<[u8; 4]>::try_from(&bytes[..4]).unwrap()),
            u16::from_be_bytes(bytes[4..].try_into().unwrap()),
        )),
        18 => SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::from(<[u8; 16]>::try_from(&bytes[..16]).unwrap()),
            u16::from_be_bytes(bytes[16..].try_into().unwrap()),
            0,
            0,
        )),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid TCP carrier address",
            ));
        }
    };
    if addr.port() == 0
        || matches!(addr, SocketAddr::V6(addr) if addr.ip().to_ipv4_mapped().is_some())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid TCP carrier port or mapped IPv6 address",
        ));
    }
    Ok(addr)
}

pub fn socket_addr(addr: &CustomAddr) -> io::Result<SocketAddr> {
    if addr.id() != TCP_DATA_TRANSPORT_ID {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "wrong transport ID",
        ));
    }
    decode(addr.data())
}


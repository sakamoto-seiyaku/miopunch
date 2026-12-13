//! Strict inner-packet parsing, checksums and stateless 4via6 translation.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};

use super::ip_pool::{VirtualNetworkPool, decode_via6, encode_via6};

pub const VN_MTU: u16 = 1280;
pub const TCP_FIN: u8 = 0x01;
pub const TCP_SYN: u8 = 0x02;
pub const TCP_RST: u8 = 0x04;
pub const TCP_ACK: u8 = 0x10;

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VnProto {
    Tcp = 6,
    Udp = 17,
    Icmp = 1,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IpVersion {
    V4,
    V6,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EmbeddedFlow {
    pub src: IpAddr,
    pub dst: IpAddr,
    pub proto: VnProto,
    pub src_port: Option<u16>,
    pub dst_port: Option<u16>,
    pub icmp_id: Option<u16>,
    pub icmp_type: Option<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedPacket {
    pub version: IpVersion,
    pub src: IpAddr,
    pub dst: IpAddr,
    pub proto: VnProto,
    pub src_port: Option<u16>,
    pub dst_port: Option<u16>,
    pub tcp_flags: Option<u8>,
    pub icmp_type: Option<u8>,
    pub icmp_code: Option<u8>,
    pub icmp_id: Option<u16>,
    pub icmp_is_error: bool,
    pub icmp_embedded_5tuple: Option<EmbeddedFlow>,
    pub ttl_or_hop_limit: u8,
    /// Offset of the transport header, including any IP extension headers.
    pub header_len: usize,
    pub total_len: usize,
}

impl ParsedPacket {
    /// Directional scheduling identity. ICMP errors lack an echo ID and are
    /// grouped by endpoints, never by the untrusted tuple inside the quote.
    pub fn scheduling_tuple(&self) -> super::acl_conntrack::FlowTuple {
        super::acl_conntrack::FlowTuple {
            local_ip: self.src,
            remote_ip: self.dst,
            local_port: self.src_port,
            remote_port: self.dst_port,
            proto: self.proto,
            icmp_id: self.icmp_id,
        }
    }

    pub fn is_echo_request(&self) -> bool {
        matches!(
            (self.version, self.icmp_type, self.icmp_code),
            (IpVersion::V4, Some(8), Some(0)) | (IpVersion::V6, Some(128), Some(0))
        )
    }

    pub fn is_echo_reply(&self) -> bool {
        matches!(
            (self.version, self.icmp_type, self.icmp_code),
            (IpVersion::V4, Some(0), Some(0)) | (IpVersion::V6, Some(129), Some(0))
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PacketDropReason {
    #[error("unsupported IP version")]
    Version,
    #[error("invalid or truncated IP or transport header")]
    Header,
    #[error("packet length does not match its header")]
    Length,
    #[error("packet exceeds the configured MTU")]
    TooLarge,
    #[error("4via6 translation would exceed the output MTU; input-family MTU is {mtu}")]
    PacketTooBig { mtu: u16 },
    #[error("invalid IP or transport checksum")]
    Checksum,
    #[error("endpoint is not a supported unicast address")]
    NonUnicast,
    #[error("TTL or hop limit exhausted")]
    HopLimit,
    #[error("inner IP fragmentation is not supported")]
    Fragment,
    #[error("unsupported IP transport or extension header")]
    Protocol,
    #[error("packet cannot be translated to the requested 4via6 endpoint")]
    Translation,
}

#[derive(Clone, Copy)]
struct IpHeader {
    version: IpVersion,
    src: IpAddr,
    dst: IpAddr,
    proto: VnProto,
    hop: u8,
    len: usize,
    total: usize,
}

fn be16(bytes: &[u8]) -> u16 {
    u16::from_be_bytes([bytes[0], bytes[1]])
}

fn v4(bytes: &[u8]) -> Ipv4Addr {
    Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3])
}

fn v6(bytes: &[u8]) -> Ipv6Addr {
    Ipv6Addr::from(<[u8; 16]>::try_from(bytes).unwrap())
}

fn unicast(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(v4) => {
            !matches!(v4.octets()[0], 0 | 224..=255) && !v4.is_loopback() && !v4.is_link_local()
        }
        IpAddr::V6(v6) => {
            !v6.is_unspecified()
                && !v6.is_loopback()
                && !v6.is_multicast()
                && !v6.is_unicast_link_local()
                && v6.to_ipv4_mapped().is_none()
        }
    }
}

fn validate_ipv4_options(mut options: &[u8]) -> Result<(), PacketDropReason> {
    while let Some(&kind) = options.first() {
        match kind {
            0 => return Ok(()), // End of options and padding.
            1 => options = &options[1..],
            // Loose and strict source routing could change the ACL-checked destination.
            131 | 137 => return Err(PacketDropReason::Protocol),
            _ => {
                let len = usize::from(*options.get(1).ok_or(PacketDropReason::Header)?);
                if len < 2 || len > options.len() {
                    return Err(PacketDropReason::Header);
                }
                options = &options[len..];
            }
        }
    }
    Ok(())
}

fn validate_ipv6_options(mut options: &[u8]) -> Result<(), PacketDropReason> {
    use PacketDropReason::{Header, Protocol};
    while let Some(&kind) = options.first() {
        if kind == 0 {
            options = &options[1..]; // Pad1 has no length byte.
            continue;
        }
        let len = usize::from(*options.get(1).ok_or(Header)?);
        let value = options.get(2..2 + len).ok_or(Header)?;
        if kind == 1 {
            if value.iter().any(|&byte| byte != 0) {
                return Err(Header); // PadN data must be zero.
            }
        } else if kind & 0xc0 != 0 {
            // All three non-skip actions discard. The parser never sends
            // ICMP Parameter Problem replies on behalf of the endpoint.
            return Err(Protocol);
        }
        options = &options[2 + len..];
    }
    Ok(())
}

fn parse_ip(raw: &[u8], quoted: bool) -> Result<IpHeader, PacketDropReason> {
    use PacketDropReason::*;
    let (version, src, dst, mut len, total, hop, mut next) = match raw.first().ok_or(Header)? >> 4 {
        4 => {
            if raw.len() < 20 {
                return Err(Header);
            }
            let len = usize::from(raw[0] & 15) * 4;
            if len < 20 {
                return Err(Header);
            }
            // Only DF is allowed; MF, a nonzero offset or the reserved bit
            // cannot enter a tunnel that never carries inner fragments.
            if be16(&raw[6..8]) & !0x4000 != 0 {
                return Err(Fragment);
            }
            (
                IpVersion::V4,
                v4(&raw[12..16]).into(),
                v4(&raw[16..20]).into(),
                len,
                usize::from(be16(&raw[2..4])),
                raw[8],
                raw[9],
            )
        }
        6 => {
            if raw.len() < 40 {
                return Err(Header);
            }
            (
                IpVersion::V6,
                v6(&raw[8..24]).into(),
                v6(&raw[24..40]).into(),
                40,
                40 + usize::from(be16(&raw[4..6])),
                raw[7],
                raw[6],
            )
        }
        _ => return Err(Version),
    };
    if total < len || len > raw.len() || (!quoted && total != raw.len()) {
        return Err(Length);
    }
    if version == IpVersion::V4 {
        validate_ipv4_options(&raw[20..len])?;
        if ipv4_header_checksum(&raw[..len]) != 0 {
            return Err(Checksum);
        }
    }
    if !unicast(src) || !unicast(dst) {
        return Err(NonUnicast);
    }
    // A Time Exceeded error can legitimately quote a packet whose TTL is zero.
    if hop == 0 && !quoted {
        return Err(HopLimit);
    }
    if version == IpVersion::V6 {
        let bound = raw.len().min(total);
        let mut extensions = 0;
        while matches!(next, 0 | 60) {
            if extensions == 4 || (next == 0 && len != 40) {
                return Err(Protocol);
            }
            if len + 2 > bound {
                return Err(Header);
            }
            let end = len + (usize::from(raw[len + 1]) + 1) * 8;
            if end > bound {
                return Err(Header);
            }
            validate_ipv6_options(&raw[len + 2..end])?;
            next = raw[len];
            len = end;
            extensions += 1;
        }
        if next == 44 {
            return Err(Fragment);
        }
    }
    let proto = match (version, next) {
        (_, 6) => VnProto::Tcp,
        (_, 17) => VnProto::Udp,
        (IpVersion::V4, 1) | (IpVersion::V6, 58) => VnProto::Icmp,
        _ => return Err(Protocol),
    };
    Ok(IpHeader {
        version,
        src,
        dst,
        proto,
        hop,
        len,
        total,
    })
}

fn echo_type(version: IpVersion, kind: u8) -> bool {
    matches!(
        (version, kind),
        (IpVersion::V4, 0 | 8) | (IpVersion::V6, 128 | 129)
    )
}

fn error_type(version: IpVersion, kind: u8) -> bool {
    matches!(
        (version, kind),
        (IpVersion::V4, 3 | 11 | 12) | (IpVersion::V6, 1..=4)
    )
}

fn embedded_flow(raw: &[u8]) -> Option<EmbeddedFlow> {
    let h = parse_ip(raw, true).ok()?;
    let transport = &raw[h.len..raw.len().min(h.total)];
    let (mut src_port, mut dst_port, mut icmp_id, mut icmp_type) = (None, None, None, None);
    match h.proto {
        VnProto::Tcp | VnProto::Udp if transport.len() >= 8 => {
            let full_len = h.total - h.len;
            if (h.proto == VnProto::Tcp && full_len < 20)
                || (h.proto == VnProto::Udp && usize::from(be16(&transport[4..])) != full_len)
            {
                return None;
            }
            src_port = Some(be16(transport));
            dst_port = Some(be16(&transport[2..]));
        }
        VnProto::Icmp
            if transport.len() >= 8 && echo_type(h.version, transport[0]) && transport[1] == 0 =>
        {
            icmp_id = Some(be16(&transport[4..]));
            icmp_type = Some(transport[0]);
        }
        _ => return None,
    }
    Some(EmbeddedFlow {
        src: h.src,
        dst: h.dst,
        proto: h.proto,
        src_port,
        dst_port,
        icmp_id,
        icmp_type,
    })
}

/// A strict parse tied to the exact immutable input, including its validated
/// transport checksum. Never substitute bytes from a different packet.
pub struct ValidatedPacket<'a> {
    raw: &'a [u8],
    parsed: ParsedPacket,
}

impl<'a> ValidatedPacket<'a> {
    pub fn parse(raw: &'a [u8], max_len: usize) -> Result<Self, PacketDropReason> {
        Ok(Self {
            raw,
            parsed: parse_unicast_l3_packet_with_max_len(raw, max_len)?,
        })
    }

    pub fn parsed(&self) -> &ParsedPacket {
        &self.parsed
    }

    pub fn transport(&self) -> &'a [u8] {
        &self.raw[self.parsed.header_len..]
    }

    /// Return the authorized socket destination and decremented hop limit.
    /// Use the original ports and borrowed TCP/UDP bytes for socket I/O only;
    /// their checksums still belong to the incoming family. ICMP needs the
    /// full translation path, including any quoted packet.
    pub fn socket_target(
        &self,
        pool: &VirtualNetworkPool,
        site: u32,
    ) -> Result<(Ipv4Addr, u8), PacketDropReason> {
        use PacketDropReason::*;
        if self.parsed.proto == VnProto::Icmp {
            return Err(Protocol);
        }
        let dst = match self.parsed.dst {
            IpAddr::V4(dst) => dst,
            IpAddr::V6(alias) => {
                let (decoded, dst) = decode_via6(pool, alias).ok_or(Translation)?;
                if self.parsed.header_len != 40 || site == 0 || decoded != site {
                    return Err(Translation);
                }
                if !unicast(dst.into()) {
                    return Err(NonUnicast);
                }
                dst
            }
        };
        if self.raw.len() > usize::from(VN_MTU) {
            return Err(PacketTooBig { mtu: VN_MTU });
        }
        if self.parsed.ttl_or_hop_limit <= 1 {
            return Err(HopLimit);
        }
        Ok((dst, self.parsed.ttl_or_hop_limit - 1))
    }
}

pub fn parse_unicast_l3_packet(raw: &[u8]) -> Result<ParsedPacket, PacketDropReason> {
    parse_unicast_l3_packet_with_max_len(raw, VN_MTU.into())
}

pub fn parse_unicast_l3_packet_with_max_len(
    raw: &[u8],
    max_len: usize,
) -> Result<ParsedPacket, PacketDropReason> {
    use PacketDropReason::*;
    if raw.len() > max_len {
        return Err(TooLarge);
    }
    let h = parse_ip(raw, false)?;
    let transport = &raw[h.len..];
    let mut packet = ParsedPacket {
        version: h.version,
        src: h.src,
        dst: h.dst,
        proto: h.proto,
        src_port: None,
        dst_port: None,
        tcp_flags: None,
        icmp_type: None,
        icmp_code: None,
        icmp_id: None,
        icmp_is_error: false,
        icmp_embedded_5tuple: None,
        ttl_or_hop_limit: h.hop,
        header_len: h.len,
        total_len: h.total,
    };
    match h.proto {
        VnProto::Tcp => {
            if transport.len() < 20 {
                return Err(Header);
            }
            let len = usize::from(transport[12] >> 4) * 4;
            if len < 20 || len > transport.len() {
                return Err(Header);
            }
            packet.tcp_flags = Some(transport[13]);
        }
        VnProto::Udp => {
            if transport.len() < 8 {
                return Err(Header);
            }
            if usize::from(be16(&transport[4..])) != transport.len() {
                return Err(Length);
            }
        }
        VnProto::Icmp => {
            if transport.len() < 8 {
                return Err(Header);
            }
            let kind = transport[0];
            packet.icmp_type = Some(kind);
            packet.icmp_code = Some(transport[1]);
            if echo_type(h.version, kind) && transport[1] == 0 {
                packet.icmp_id = Some(be16(&transport[4..]));
            } else if error_type(h.version, kind) {
                packet.icmp_is_error = true;
                packet.icmp_embedded_5tuple = embedded_flow(&transport[8..]);
            } else {
                // In particular, do not tunnel discovery, redirect or router control.
                return Err(Protocol);
            }
        }
    }
    if h.proto != VnProto::Icmp {
        packet.src_port = Some(be16(transport));
        packet.dst_port = Some(be16(&transport[2..]));
    }
    let zero_udp = h.proto == VnProto::Udp && be16(&transport[6..]) == 0;
    if zero_udp {
        if h.version == IpVersion::V6 {
            return Err(Checksum);
        }
    } else if transport_checksum(transport, h.proto, h.src, h.dst) != 0 {
        return Err(Checksum);
    }
    Ok(packet)
}

// An even block boundary keeps an odd final byte in the high octet.
// A full block adds at most 32768 * 65535 before folding.
fn checksum_sum(sum: u32, bytes: &[u8]) -> u32 {
    let mut wide = u64::from(sum);
    for block in bytes.chunks(65536) {
        let mut words = block.chunks_exact(2);
        for word in &mut words {
            wide += u64::from(be16(word));
        }
        if let Some(&last) = words.remainder().first() {
            wide += u64::from(last) << 8;
        }
        wide = (wide & 0xffff) + (wide >> 16);
    }
    wide as u32
}

fn finish_checksum(mut sum: u32) -> u16 {
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Compute with the checksum field zeroed; verification returns zero.
pub fn ipv4_header_checksum(header: &[u8]) -> u16 {
    finish_checksum(checksum_sum(0, header))
}

fn pseudo_v4(src: Ipv4Addr, dst: Ipv4Addr, protocol: u8, len: u16) -> [u8; 12] {
    let mut pseudo = [0; 12];
    pseudo[..4].copy_from_slice(&src.octets());
    pseudo[4..8].copy_from_slice(&dst.octets());
    pseudo[9] = protocol;
    pseudo[10..].copy_from_slice(&len.to_be_bytes());
    pseudo
}

fn pseudo_v6(src: Ipv6Addr, dst: Ipv6Addr, next: u8, len: u32) -> [u8; 40] {
    let mut pseudo = [0; 40];
    pseudo[..16].copy_from_slice(&src.octets());
    pseudo[16..32].copy_from_slice(&dst.octets());
    pseudo[32..36].copy_from_slice(&len.to_be_bytes());
    pseudo[39] = next;
    pseudo
}

/// Internet checksum including the IPv4 pseudo-header. The protocol is its
/// wire number and the segment must fit into an IPv4 packet.
pub fn transport_checksum_v4(src: Ipv4Addr, dst: Ipv4Addr, protocol: u8, segment: &[u8]) -> u16 {
    let pseudo = pseudo_v4(
        src,
        dst,
        protocol,
        segment.len().try_into().expect("IPv4 segment length"),
    );
    finish_checksum(checksum_sum(checksum_sum(0, &pseudo), segment))
}

/// Internet checksum including the IPv6 pseudo-header (use 58 for ICMPv6).
pub fn transport_checksum_v6(src: Ipv6Addr, dst: Ipv6Addr, next: u8, segment: &[u8]) -> u16 {
    let pseudo = pseudo_v6(
        src,
        dst,
        next,
        segment.len().try_into().expect("IPv6 segment length"),
    );
    finish_checksum(checksum_sum(checksum_sum(0, &pseudo), segment))
}

fn checksum_offset(proto: VnProto) -> usize {
    match proto {
        VnProto::Tcp => 16,
        VnProto::Udp => 6,
        VnProto::Icmp => 2,
    }
}

fn put_checksum(bytes: &mut [u8], offset: usize, value: u16, proto: VnProto) {
    // A computed UDP zero is encoded as all ones, not as “checksum absent”.
    let value = if value == 0 && proto == VnProto::Udp {
        u16::MAX
    } else {
        value
    };
    bytes[offset..offset + 2].copy_from_slice(&value.to_be_bytes());
}

fn transport_checksum(segment: &[u8], proto: VnProto, src: IpAddr, dst: IpAddr) -> u16 {
    match (src, dst) {
        (IpAddr::V4(_), IpAddr::V4(_)) if proto == VnProto::Icmp => ipv4_header_checksum(segment),
        (IpAddr::V4(src), IpAddr::V4(dst)) => transport_checksum_v4(src, dst, proto as u8, segment),
        (IpAddr::V6(src), IpAddr::V6(dst)) => {
            transport_checksum_v6(src, dst, ipv6_next(proto), segment)
        }
        _ => unreachable!("one IP family per packet"),
    }
}

fn set_transport_checksum(segment: &mut [u8], proto: VnProto, src: IpAddr, dst: IpAddr) {
    let offset = checksum_offset(proto);
    segment[offset..offset + 2].fill(0);
    let sum = transport_checksum(segment, proto, src, dst);
    put_checksum(segment, offset, sum, proto);
}

fn set_ipv4_checksum(header: &mut [u8]) {
    header[10..12].fill(0);
    let sum = ipv4_header_checksum(header);
    header[10..12].copy_from_slice(&sum.to_be_bytes());
}

/// Rewrite an IPv4 packet in place; port arguments are optional and only
/// valid for TCP/UDP. The packet is unchanged if validation fails.
pub fn rewrite_ipv4_endpoints(
    raw: &mut [u8],
    src: Ipv4Addr,
    dst: Ipv4Addr,
    src_port: Option<u16>,
    dst_port: Option<u16>,
) -> Result<(), PacketDropReason> {
    let packet = parse_unicast_l3_packet_with_max_len(raw, usize::MAX)?;
    if packet.version != IpVersion::V4
        || (packet.proto == VnProto::Icmp && (src_port.is_some() || dst_port.is_some()))
    {
        return Err(PacketDropReason::Translation);
    }
    if !unicast(src.into()) || !unicast(dst.into()) {
        return Err(PacketDropReason::NonUnicast);
    }
    let (header, segment) = raw.split_at_mut(packet.header_len);
    header[12..16].copy_from_slice(&src.octets());
    header[16..20].copy_from_slice(&dst.octets());
    if let Some(port) = src_port {
        segment[..2].copy_from_slice(&port.to_be_bytes());
    }
    if let Some(port) = dst_port {
        segment[2..4].copy_from_slice(&port.to_be_bytes());
    }
    set_ipv4_checksum(header);
    set_transport_checksum(segment, packet.proto, src.into(), dst.into());
    Ok(())
}

pub fn decrement_ttl_or_hop_limit(raw: &mut [u8]) -> Result<(), PacketDropReason> {
    let h = parse_ip(raw, false)?;
    if h.hop <= 1 {
        return Err(PacketDropReason::HopLimit);
    }
    match h.version {
        IpVersion::V4 => {
            raw[8] -= 1;
            set_ipv4_checksum(&mut raw[..h.len]);
        }
        IpVersion::V6 => raw[7] -= 1,
    }
    Ok(())
}

fn ipv6_next(proto: VnProto) -> u8 {
    if proto == VnProto::Icmp {
        58
    } else {
        proto as u8
    }
}

fn ipv4_header(
    src: Ipv4Addr,
    dst: Ipv4Addr,
    proto: VnProto,
    ttl: u8,
    tos: u8,
    total: u16,
) -> [u8; 20] {
    let mut header = [0; 20];
    header[0] = 0x45;
    header[1] = tos;
    header[2..4].copy_from_slice(&total.to_be_bytes());
    header[6] = 0x40; // DF
    header[8] = ttl;
    header[9] = proto as u8;
    header[12..16].copy_from_slice(&src.octets());
    header[16..20].copy_from_slice(&dst.octets());
    set_ipv4_checksum(&mut header);
    header
}

fn ipv6_header(
    src: Ipv6Addr,
    dst: Ipv6Addr,
    proto: VnProto,
    hop: u8,
    traffic_class: u8,
    payload_len: u16,
) -> [u8; 40] {
    let mut header = [0; 40];
    header[0] = 0x60 | (traffic_class >> 4);
    header[1] = traffic_class << 4;
    header[4..6].copy_from_slice(&payload_len.to_be_bytes());
    header[6] = ipv6_next(proto);
    header[7] = hop;
    header[8..24].copy_from_slice(&src.octets());
    header[24..].copy_from_slice(&dst.octets());
    header
}

/// Encode locally generated TCP/UDP directly in the final family. The
/// transport header includes TCP options but not the borrowed flight bytes.
pub fn build_transport_reply(
    src: IpAddr,
    dst: IpAddr,
    proto: VnProto,
    header: &[u8],
    payload: &[u8],
) -> Result<Vec<u8>, PacketDropReason> {
    use PacketDropReason::*;
    if !unicast(src) || !unicast(dst) {
        return Err(NonUnicast);
    }
    match proto {
        VnProto::Tcp if header.len() >= 20 && usize::from(header[12] >> 4) * 4 == header.len() => {}
        VnProto::Udp if header.len() == 8 => {}
        VnProto::Icmp => return Err(Protocol),
        _ => return Err(Header),
    }
    let ip_len = if src.is_ipv4() { 20 } else { 40 };
    let len = header.len() + payload.len();
    if ip_len + len > usize::from(VN_MTU) {
        return Err(TooLarge);
    }
    let mut raw = Vec::with_capacity(ip_len + len);
    match (src, dst) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            raw.extend_from_slice(&ipv4_header(a, b, proto, 64, 0, (ip_len + len) as u16))
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            raw.extend_from_slice(&ipv6_header(a, b, proto, 64, 0, len as u16))
        }
        _ => return Err(Translation),
    }
    raw.extend_from_slice(header);
    raw.extend_from_slice(payload);
    if proto == VnProto::Udp {
        raw[ip_len + 4..ip_len + 6].copy_from_slice(&(len as u16).to_be_bytes());
    }
    set_transport_checksum(&mut raw[ip_len..], proto, src, dst);
    Ok(raw)
}

// For validated TCP/UDP only the pseudo-header changes. IPv4 UDP zero
// carries no checksum, so an IPv6 conversion must compute it from scratch.
fn append_translated(
    raw: &mut Vec<u8>,
    packet: &ParsedPacket,
    segment: &[u8],
    src: IpAddr,
    dst: IpAddr,
) {
    let start = raw.len();
    raw.extend_from_slice(segment);
    let offset = checksum_offset(packet.proto);
    let old = be16(&segment[offset..]);
    if packet.proto == VnProto::Udp && old == 0 {
        set_transport_checksum(&mut raw[start..], packet.proto, src, dst);
        return;
    }
    let before = pseudo_checksum(packet.src, packet.dst, packet.proto, segment.len());
    let after = pseudo_checksum(src, dst, packet.proto, segment.len());
    let sum = u32::from(!old) + u32::from(before) + u32::from(!after);
    put_checksum(
        &mut raw[start..],
        offset,
        finish_checksum(sum),
        packet.proto,
    );
}

/// Translate only after the caller has authorized the original site/target.
/// IP options and extension headers are not carried across address families.
pub fn translate_via6_to_ipv4(
    raw_v6: &[u8],
    pool: &VirtualNetworkPool,
    translated_src_v4: Ipv4Addr,
) -> Result<(u32, Vec<u8>), PacketDropReason> {
    use PacketDropReason::*;
    let packet = parse_unicast_l3_packet_with_max_len(raw_v6, usize::MAX)?;
    let IpAddr::V6(dst_v6) = packet.dst else {
        return Err(Translation);
    };
    if packet.header_len != 40 {
        return Err(Translation);
    }
    let (site, dst) = decode_via6(pool, dst_v6).ok_or(Translation)?;
    if !unicast(dst.into()) || !unicast(translated_src_v4.into()) {
        return Err(NonUnicast);
    }
    if raw_v6.len() > usize::from(VN_MTU) {
        return Err(PacketTooBig { mtu: VN_MTU });
    }
    let tos = (raw_v6[0] << 4) | (raw_v6[1] >> 4);
    if packet.proto != VnProto::Icmp {
        let mut raw = Vec::with_capacity(raw_v6.len() - 20);
        raw.extend_from_slice(&ipv4_header(
            translated_src_v4,
            dst,
            packet.proto,
            packet.ttl_or_hop_limit,
            tos,
            (raw_v6.len() - 20) as u16,
        ));
        append_translated(
            &mut raw,
            &packet,
            &raw_v6[40..],
            translated_src_v4.into(),
            dst.into(),
        );
        return Ok((site, raw));
    }
    let mut payload = raw_v6[40..].to_vec();
    match (payload[0], payload[1]) {
        (128, 0) => payload[0] = 8,
        (129, 0) => payload[0] = 0,
        (2, 0) => translate_v6_ptb(&mut payload, packet.src, dst_v6, translated_src_v4, dst)?,
        _ => return Err(Translation),
    }
    let mut raw = ipv4_header(
        translated_src_v4,
        dst,
        packet.proto,
        packet.ttl_or_hop_limit,
        tos,
        (20 + payload.len()) as u16,
    )
    .to_vec();
    set_transport_checksum(
        &mut payload,
        packet.proto,
        translated_src_v4.into(),
        dst.into(),
    );
    raw.extend(payload);
    Ok((site, raw))
}

/// Translate a return packet from the originally selected site. The caller
/// supplies the original IPv6 initiator after route and flow validation.
pub fn translate_ipv4_to_via6(
    raw_v4: &[u8],
    pool: &VirtualNetworkPool,
    site_id: u32,
    dst_v6: Ipv6Addr,
) -> Result<Vec<u8>, PacketDropReason> {
    use PacketDropReason::*;
    let packet = parse_unicast_l3_packet_with_max_len(raw_v4, usize::MAX)?;
    let (IpAddr::V4(src), IpAddr::V4(dst)) = (packet.src, packet.dst) else {
        return Err(Translation);
    };
    if site_id == 0 || packet.header_len != 20 {
        return Err(Translation);
    }
    if !unicast(dst_v6.into()) {
        return Err(NonUnicast);
    }
    let src_v6 = encode_via6(pool, site_id, src);
    if packet.proto != VnProto::Icmp {
        if raw_v4.len() + 20 > usize::from(VN_MTU) {
            return Err(PacketTooBig { mtu: VN_MTU - 20 });
        }
        let mut raw = Vec::with_capacity(raw_v4.len() + 20);
        raw.extend_from_slice(&ipv6_header(
            src_v6,
            dst_v6,
            packet.proto,
            packet.ttl_or_hop_limit,
            raw_v4[1],
            (raw_v4.len() - 20) as u16,
        ));
        append_translated(
            &mut raw,
            &packet,
            &raw_v4[20..],
            src_v6.into(),
            dst_v6.into(),
        );
        return Ok(raw);
    }
    let mut payload = raw_v4[20..].to_vec();
    match (payload[0], payload[1]) {
        (8, 0) => payload[0] = 128,
        (0, 0) => payload[0] = 129,
        (3 | 11, _) => translate_v4_error(&mut payload, pool, site_id, dst, dst_v6)?,
        _ => return Err(Translation),
    }
    if 40 + payload.len() > usize::from(VN_MTU) {
        return Err(PacketTooBig { mtu: VN_MTU - 20 });
    }
    set_transport_checksum(&mut payload, packet.proto, src_v6.into(), dst_v6.into());
    let mut raw = ipv6_header(
        src_v6,
        dst_v6,
        packet.proto,
        packet.ttl_or_hop_limit,
        raw_v4[1],
        payload.len() as u16,
    )
    .to_vec();
    raw.extend_from_slice(&payload);
    Ok(raw)
}

fn translate_v6_ptb(
    payload: &mut Vec<u8>,
    sender: IpAddr,
    alias: Ipv6Addr,
    sender_v4: Ipv4Addr,
    site_host: Ipv4Addr,
) -> Result<(), PacketDropReason> {
    use PacketDropReason::Translation;
    let quote = &payload[8..];
    let h = parse_ip(quote, true)?;
    // The quoted packet must be the reverse of the endpoints the caller is
    // translating. Do not invent a mapping to a different flow or site.
    if h.len != 40
        || h.src != IpAddr::V6(alias)
        || h.dst != sender
        || embedded_flow(quote).is_none()
    {
        return Err(Translation);
    }
    let transport_len = h.total - h.len;
    let total = u16::try_from(20 + transport_len).map_err(|_| Translation)?;
    let tos = (quote[0] << 4) | (quote[1] >> 4);
    let max_quote_len = 576 - 28 - 20;
    let mut transport = quote[h.len..quote.len().min(h.total).min(h.len + max_quote_len)].to_vec();
    translate_quoted_transport(&mut transport, h, site_host.into(), sender_v4.into());

    let mtu = u32::from_be_bytes(payload[4..8].try_into().unwrap())
        .saturating_sub(20)
        .clamp(68, u32::from(VN_MTU - 20)) as u16;
    payload[0] = 3;
    payload[1] = 4;
    payload[4..6].fill(0);
    payload[6..8].copy_from_slice(&mtu.to_be_bytes());
    payload.truncate(8);
    payload.extend_from_slice(&ipv4_header(
        site_host, sender_v4, h.proto, h.hop, tos, total,
    ));
    payload.extend_from_slice(&transport);
    Ok(())
}

fn translate_v4_error(
    payload: &mut Vec<u8>,
    pool: &VirtualNetworkPool,
    site: u32,
    return_dst: Ipv4Addr,
    initiator: Ipv6Addr,
) -> Result<(), PacketDropReason> {
    use PacketDropReason::Translation;
    let quote = &payload[8..];
    let h = parse_ip(quote, true)?;
    let (IpAddr::V4(src), IpAddr::V4(dst)) = (h.src, h.dst) else {
        return Err(Translation);
    };
    if src != return_dst || h.len != 20 || embedded_flow(quote).is_none() {
        return Err(Translation);
    }
    let target = encode_via6(pool, site, dst);
    let transport_len = h.total - h.len;
    let quoted_tos = quote[1];
    // Leave room for the translated IPv6 and ICMP headers; never emit an
    // ICMPv6 error larger than the minimum IPv6 MTU.
    let max_quote_len = usize::from(VN_MTU) - 48 - 40;
    let mut transport = quote[h.len..quote.len().min(h.total).min(h.len + max_quote_len)].to_vec();
    translate_quoted_transport(&mut transport, h, initiator.into(), target.into());

    let (kind, code, field): (u8, u8, u32) = match (payload[0], payload[1]) {
        (3, 0 | 1 | 5..=8 | 11 | 12) => (1, 0, 0),
        (3, 2) => (4, 1, 6), // Unrecognized Next Header; pointer to Next Header.
        (3, 3) => (1, 4, 0),
        // The IPv6 next hop is fixed at 1280, also the minimum advertised MTU.
        (3, 4) => (2, 0, u32::from(VN_MTU)),
        (3, 9 | 10 | 13 | 15) => (1, 1, 0),
        (11, code @ 0..=1) => (3, code, 0),
        _ => return Err(Translation),
    };
    payload[0] = kind;
    payload[1] = code;
    payload[4..8].copy_from_slice(&field.to_be_bytes());
    payload.truncate(8);
    payload.extend_from_slice(&ipv6_header(
        initiator,
        target,
        h.proto,
        h.hop,
        quoted_tos,
        transport_len as u16,
    ));
    payload.extend_from_slice(&transport);
    Ok(())
}

fn pseudo_checksum(src: IpAddr, dst: IpAddr, proto: VnProto, len: usize) -> u16 {
    match (src, dst) {
        (IpAddr::V4(_), IpAddr::V4(_)) if proto == VnProto::Icmp => u16::MAX,
        (IpAddr::V4(src), IpAddr::V4(dst)) => {
            ipv4_header_checksum(&pseudo_v4(src, dst, proto as u8, len as u16))
        }
        (IpAddr::V6(src), IpAddr::V6(dst)) => {
            ipv4_header_checksum(&pseudo_v6(src, dst, ipv6_next(proto), len as u32))
        }
        _ => unreachable!("one IP family per packet"),
    }
}

fn translate_quoted_transport(transport: &mut [u8], h: IpHeader, src: IpAddr, dst: IpAddr) {
    let len = h.total - h.len;
    let old_type = be16(transport);
    if h.proto == VnProto::Icmp {
        transport[0] = match transport[0] {
            8 => 128,
            0 => 129,
            128 => 8,
            129 => 0,
            _ => unreachable!("embedded_flow only accepts echo"),
        };
    }
    if transport.len() == len {
        set_transport_checksum(transport, h.proto, src, dst);
        return;
    }
    let offset = checksum_offset(h.proto);
    if transport.len() >= offset + 2 {
        let old = be16(&transport[offset..]);
        // A missing IPv4 UDP checksum cannot be reconstructed from a quote.
        if old == 0 && h.proto == VnProto::Udp {
            return;
        }
        let old_pseudo = pseudo_checksum(h.src, h.dst, h.proto, len);
        let new_pseudo = pseudo_checksum(src, dst, h.proto, len);
        let mut sum = u32::from(!old) + u32::from(old_pseudo) + u32::from(!new_pseudo);
        if h.proto == VnProto::Icmp {
            sum += u32::from(!old_type) + u32::from(be16(transport));
        }
        put_checksum(transport, offset, finish_checksum(sum), h.proto);
    }
}

pub fn build_icmp_packet_too_big(
    orig_packet: &[u8],
    responder_ip: IpAddr,
    mtu: u16,
) -> Option<Vec<u8>> {
    let packet = parse_unicast_l3_packet_with_max_len(orig_packet, usize::MAX).ok()?;
    if orig_packet.len() <= usize::from(mtu) || packet.icmp_is_error || !unicast(responder_ip) {
        return None;
    }
    let mut message = vec![0; 8];
    let (mut header, quote_len) = match (responder_ip, packet.src) {
        (IpAddr::V4(src), IpAddr::V4(dst)) => {
            message[0] = 3;
            message[1] = 4;
            message[6..8].copy_from_slice(&mtu.to_be_bytes());
            let quote_len = orig_packet.len().min(576 - 28);
            (
                ipv4_header(src, dst, VnProto::Icmp, 64, 0, (28 + quote_len) as u16).to_vec(),
                quote_len,
            )
        }
        (IpAddr::V6(src), IpAddr::V6(dst)) => {
            message[0] = 2;
            message[4..8].copy_from_slice(&u32::from(mtu).to_be_bytes());
            let quote_len = orig_packet.len().min(usize::from(VN_MTU) - 48);
            (
                ipv6_header(src, dst, VnProto::Icmp, 64, 0, (8 + quote_len) as u16).to_vec(),
                quote_len,
            )
        }
        _ => return None,
    };
    message.extend_from_slice(&orig_packet[..quote_len]);
    set_transport_checksum(&mut message, VnProto::Icmp, responder_ip, packet.src);
    header.extend_from_slice(&message);
    Some(header)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::management_auth::NetworkAnchor;
    use p2panda_core::{Hash, SigningKey};

    const SOURCE_V4: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 25);
    const DEST_V4: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 27);

    fn addresses_v6() -> (Ipv6Addr, Ipv6Addr) {
        (
            "fd00:1111::1234".parse().unwrap(),
            "fd00:2222::5678".parse().unwrap(),
        )
    }

    fn pool() -> VirtualNetworkPool {
        VirtualNetworkPool::for_anchor(&NetworkAnchor {
            root: SigningKey::generate().verifying_key(),
            genesis: Hash::digest(b"packets"),
        })
    }

    fn segment(proto: VnProto, version: IpVersion, echo_reply: bool) -> Vec<u8> {
        match proto {
            VnProto::Tcp => {
                let mut bytes = vec![0; 23];
                bytes[..4].copy_from_slice(&[0x11, 0x11, 0x22, 0x22]);
                bytes[12] = 0x50;
                bytes[13] = TCP_SYN;
                bytes[20..].copy_from_slice(b"tcp");
                bytes
            }
            VnProto::Udp => vec![0x11, 0x11, 0x22, 0x22, 0, 11, 0, 0, 0xdd, 0x10, 0x7f],
            VnProto::Icmp => {
                let kind = match (version, echo_reply) {
                    (IpVersion::V4, false) => 8,
                    (IpVersion::V4, true) => 0,
                    (IpVersion::V6, false) => 128,
                    (IpVersion::V6, true) => 129,
                };
                vec![kind, 0, 0, 0, 0x11, 0x11, 0, 42, 0xde, 0xad, 0xbe]
            }
        }
    }

    fn packet_v4(src: Ipv4Addr, dst: Ipv4Addr, proto: VnProto, mut data: Vec<u8>) -> Vec<u8> {
        let mut raw = ipv4_header(src, dst, proto, 42, 0xa2, (20 + data.len()) as u16).to_vec();
        set_transport_checksum(&mut data, proto, src.into(), dst.into());
        raw.extend(data);
        raw
    }

    fn packet_v6(src: Ipv6Addr, dst: Ipv6Addr, proto: VnProto, mut data: Vec<u8>) -> Vec<u8> {
        let mut raw = ipv6_header(src, dst, proto, 42, 0xa2, data.len() as u16).to_vec();
        set_transport_checksum(&mut data, proto, src.into(), dst.into());
        raw.extend(data);
        raw
    }

    #[test]
    fn block_checksums_match_word_folding_across_odd_boundaries_and_carries() {
        for len in [0, 1, 2, 19, 1221, 65535, 65536, 65537, 262145] {
            for fill in [0xff, 0x55] {
                let mut bytes = vec![fill; len];
                if len > 2 {
                    bytes[1] = 0x7b;
                }
                let mut sum = 0u32;
                for pair in bytes.chunks(2) {
                    sum += (u32::from(pair[0]) << 8) + u32::from(pair.get(1).copied().unwrap_or(0));
                    sum = (sum & 0xffff) + (sum >> 16);
                }
                assert_eq!(ipv4_header_checksum(&bytes), finish_checksum(sum));
            }
        }
    }

    #[test]
    fn socket_view_and_direct_replies_use_original_transport_and_final_family() {
        let pool = pool();
        let initiator = addresses_v6().0;
        let alias = encode_via6(&pool, 79, DEST_V4);
        for proto in [VnProto::Tcp, VnProto::Udp] {
            let bytes = segment(proto, IpVersion::V6, false);
            let len = if proto == VnProto::Tcp { 20 } else { 8 };
            let raw = packet_v6(initiator, alias, proto, bytes.clone());
            let packet = ValidatedPacket::parse(&raw, 1280).unwrap();
            assert_eq!(packet.transport().as_ptr(), raw[40..].as_ptr());
            assert_eq!(packet.socket_target(&pool, 79), Ok((DEST_V4, 41)));
            assert_eq!(
                packet.socket_target(&pool, 80),
                Err(PacketDropReason::Translation)
            );
            for (src, dst) in [
                (IpAddr::V6(alias), IpAddr::V6(initiator)),
                (DEST_V4.into(), SOURCE_V4.into()),
            ] {
                let reply =
                    build_transport_reply(src, dst, proto, &bytes[..len], &bytes[len..]).unwrap();
                let parsed = ValidatedPacket::parse(&reply, 1280).unwrap();
                assert_eq!(parsed.parsed().src, src);
                assert_eq!(&parsed.transport()[len..], &bytes[len..]);
            }
        }
        let mut udp = packet_v4(
            DEST_V4,
            SOURCE_V4,
            VnProto::Udp,
            segment(VnProto::Udp, IpVersion::V4, false),
        );
        udp[26..28].fill(0);
        let converted = translate_ipv4_to_via6(&udp, &pool, 79, initiator).unwrap();
        assert_ne!(be16(&converted[46..]), 0);
        assert!(parse_unicast_l3_packet(&converted).is_ok());
    }

    #[test]
    fn parses_both_families_and_rewrites_ipv4_checksums() {
        let (src6, dst6) = addresses_v6();
        for proto in [VnProto::Tcp, VnProto::Udp, VnProto::Icmp] {
            let mut v4 = packet_v4(
                SOURCE_V4,
                DEST_V4,
                proto,
                segment(proto, IpVersion::V4, false),
            );
            let v6 = packet_v6(src6, dst6, proto, segment(proto, IpVersion::V6, false));
            let parsed4 = parse_unicast_l3_packet(&v4).unwrap();
            let parsed6 = parse_unicast_l3_packet(&v6).unwrap();
            assert_eq!(parsed4.proto, proto);
            assert_eq!(parsed6.proto, proto);
            assert_eq!(parsed6.version, IpVersion::V6);
            assert_eq!(parsed4.src_port, parsed6.src_port);
            assert_eq!(
                parsed4.tcp_flags,
                (proto == VnProto::Tcp).then_some(TCP_SYN)
            );
            assert_eq!(parsed6.is_echo_request(), proto == VnProto::Icmp);
            assert_eq!(parsed4.icmp_id, parsed6.icmp_id);
            assert_eq!(
                transport_checksum_v6(src6, dst6, ipv6_next(proto), &v6[40..]),
                0
            );
            let port = (proto != VnProto::Icmp).then_some(65500);
            rewrite_ipv4_endpoints(&mut v4, DEST_V4, SOURCE_V4, port, None).unwrap();
            decrement_ttl_or_hop_limit(&mut v4).unwrap();
            let rewritten = parse_unicast_l3_packet(&v4).unwrap();
            assert_eq!(
                (rewritten.src, rewritten.dst),
                (IpAddr::V4(DEST_V4), IpAddr::V4(SOURCE_V4))
            );
            assert_eq!(rewritten.src_port, port);
            assert_eq!(rewritten.ttl_or_hop_limit, 41);
            assert_eq!(ipv4_header_checksum(&v4[..20]), 0);
            let sum = if proto == VnProto::Icmp {
                ipv4_header_checksum(&v4[20..])
            } else {
                transport_checksum_v4(DEST_V4, SOURCE_V4, proto as u8, &v4[20..])
            };
            assert_eq!(sum, 0);
        }
        // RFC 1071's example byte sequence, independent of the writers above.
        assert_eq!(
            ipv4_header_checksum(&[0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7]),
            0x220d
        );
    }

    #[test]
    fn rejects_non_unicast_fragments_bad_lengths_protocols_and_expired_hops() {
        let raw = packet_v4(
            SOURCE_V4,
            DEST_V4,
            VnProto::Udp,
            segment(VnProto::Udp, IpVersion::V4, false),
        );
        for address in [
            "0.0.0.0",
            "127.1.2.3",
            "169.254.1.1",
            "224.1.2.3",
            "241.0.0.1",
            "255.255.255.255",
        ] {
            let mut invalid = raw.clone();
            invalid[16..20].copy_from_slice(&address.parse::<Ipv4Addr>().unwrap().octets());
            set_ipv4_checksum(&mut invalid[..20]);
            assert_eq!(
                parse_unicast_l3_packet(&invalid),
                Err(PacketDropReason::NonUnicast)
            );
        }
        for (byte, value, reason) in [
            (8, 0, PacketDropReason::HopLimit),
            (9, 2, PacketDropReason::Protocol),
            (9, 47, PacketDropReason::Protocol),
            (6, 0x20, PacketDropReason::Fragment),
            (7, 1, PacketDropReason::Fragment),
            (25, 9, PacketDropReason::Length),
        ] {
            let mut invalid = raw.clone();
            invalid[byte] = value;
            set_ipv4_checksum(&mut invalid[..20]);
            assert_eq!(parse_unicast_l3_packet(&invalid), Err(reason));
        }
        assert_eq!(
            parse_unicast_l3_packet(&raw[..raw.len() - 1]),
            Err(PacketDropReason::Length)
        );
        let mut trailing = raw.clone();
        trailing.push(0);
        assert_eq!(
            parse_unicast_l3_packet(&trailing),
            Err(PacketDropReason::Length)
        );
        let mut options = raw.clone();
        options.splice(20..20, [1, 0, 0, 0]);
        options[0] = 0x46;
        let total = options.len() as u16;
        options[2..4].copy_from_slice(&total.to_be_bytes());
        set_ipv4_checksum(&mut options[..24]);
        assert_eq!(parse_unicast_l3_packet(&options).unwrap().header_len, 24);
        options[20] = 131;
        set_ipv4_checksum(&mut options[..24]);
        assert_eq!(
            parse_unicast_l3_packet(&options),
            Err(PacketDropReason::Protocol)
        );
        let (src6, dst6) = addresses_v6();
        let raw_v6 = packet_v6(
            src6,
            dst6,
            VnProto::Udp,
            segment(VnProto::Udp, IpVersion::V6, false),
        );
        for address in ["::", "::1", "fe90::1", "ff00::1", "::ffff:127.0.0.1"] {
            let mut invalid = raw_v6.clone();
            invalid[8..24].copy_from_slice(&address.parse::<Ipv6Addr>().unwrap().octets());
            assert_eq!(
                parse_unicast_l3_packet(&invalid),
                Err(PacketDropReason::NonUnicast)
            );
        }
        for (byte, value, reason) in [
            (7, 0, PacketDropReason::HopLimit),
            (6, 44, PacketDropReason::Fragment),
            (6, 43, PacketDropReason::Protocol),
            (6, 1, PacketDropReason::Protocol),
        ] {
            let mut invalid = raw_v6.clone();
            invalid[byte] = value;
            assert_eq!(parse_unicast_l3_packet(&invalid), Err(reason));
        }
        for count in [1, 4, 5] {
            let mut opts = raw_v6.clone();
            opts[6] = 60;
            let mut headers = vec![0; 8 * count];
            for index in 0..count {
                headers[index * 8] = if index == count - 1 { 17 } else { 60 };
            }
            opts.splice(40..40, headers);
            let payload = (opts.len() - 40) as u16;
            opts[4..6].copy_from_slice(&payload.to_be_bytes());
            if count <= 4 {
                assert_eq!(
                    parse_unicast_l3_packet(&opts).unwrap().header_len,
                    40 + 8 * count
                );
            } else {
                assert_eq!(
                    parse_unicast_l3_packet(&opts),
                    Err(PacketDropReason::Protocol)
                );
            }
        }
    }

    #[test]
    fn validates_header_and_transport_checksums_and_allows_only_ipv4_udp_zero() {
        let (src, dst) = addresses_v6();
        for proto in [VnProto::Tcp, VnProto::Udp, VnProto::Icmp] {
            let mut v4 = packet_v4(
                SOURCE_V4,
                DEST_V4,
                proto,
                segment(proto, IpVersion::V4, false),
            );
            let mut v6 = packet_v6(src, dst, proto, segment(proto, IpVersion::V6, false));
            *v4.last_mut().unwrap() ^= 1;
            *v6.last_mut().unwrap() ^= 1;
            assert_eq!(
                parse_unicast_l3_packet(&v4),
                Err(PacketDropReason::Checksum)
            );
            assert_eq!(
                parse_unicast_l3_packet(&v6),
                Err(PacketDropReason::Checksum)
            );
            if proto == VnProto::Udp {
                v4[26..28].fill(0);
                v6[46..48].fill(0);
                assert!(parse_unicast_l3_packet(&v4).is_ok());
                assert_eq!(
                    parse_unicast_l3_packet(&v6),
                    Err(PacketDropReason::Checksum)
                );
                v4[10] ^= 1;
                assert_eq!(
                    parse_unicast_l3_packet(&v4),
                    Err(PacketDropReason::Checksum)
                );
            }
        }
    }

    #[test]
    fn scheduling_preserves_udp_ports_across_options_and_fragmentation() {
        use super::super::fragment::{SchedulingKey, encode_datagrams};
        let (src, dst) = addresses_v6();
        let key = |port: u16, options: bool, budget| {
            let mut segment = vec![0; 512];
            segment[..2].copy_from_slice(&port.to_be_bytes());
            segment[2..6].copy_from_slice(&[0, 53, 2, 0]);
            let mut raw = packet_v6(src, dst, VnProto::Udp, segment);
            if options {
                raw[6] = 60;
                raw.splice(40..40, [17, 0, 1, 4, 0, 0, 0, 0]);
                raw[4..6].copy_from_slice(&520u16.to_be_bytes());
            }
            let packet = parse_unicast_l3_packet(&raw).unwrap();
            let key = SchedulingKey::new(7, packet.scheduling_tuple());
            let frames = encode_datagrams(1, 7, &raw, budget).unwrap();
            assert_eq!(frames.len(), if budget == 340 { 2 } else { 1 });
            key
        };
        let a = key(101, false, 1280);
        for budget in [340, 1280] {
            assert_eq!(key(101, true, budget), a);
            assert_ne!(key(102, true, budget), a);
        }
    }

    #[test]
    fn ipv6_options_cannot_overrun_or_bypass_discard_actions() {
        let (src, dst) = addresses_v6();
        let udp = packet_v6(
            src,
            dst,
            VnProto::Udp,
            segment(VnProto::Udp, IpVersion::V6, false),
        );
        for extension in [0, 60] {
            for (options, expected) in [
                ([0, 0x22, 1, 0xab, 1, 0], Ok(48)), // Pad1, skip unknown, empty PadN
                ([1, 4, 0, 0, 0, 0], Ok(48)),
                ([1, 4, 0, 0, 1, 0], Err(PacketDropReason::Header)),
                ([0, 0, 0, 0, 0, 0x22], Err(PacketDropReason::Header)),
                ([0x22, 5, 0, 0, 0, 0], Err(PacketDropReason::Header)),
                ([0x40, 4, 0, 0, 0, 0], Err(PacketDropReason::Protocol)),
                ([0x80, 4, 0, 0, 0, 0], Err(PacketDropReason::Protocol)),
                ([0xc0, 4, 0, 0, 0, 0], Err(PacketDropReason::Protocol)),
            ] {
                let mut raw = udp.clone();
                raw[6] = extension;
                raw.splice(40..40, [17, 0].into_iter().chain(options));
                let payload_len = (raw.len() - 40) as u16;
                raw[4..6].copy_from_slice(&payload_len.to_be_bytes());
                assert_eq!(
                    parse_unicast_l3_packet(&raw).map(|p| p.header_len),
                    expected
                );
            }
        }
    }

    #[test]
    fn stateless_via6_translation_preserves_transport_and_checksums() {
        let pool = pool();
        let initiator = addresses_v6().0;
        let site = 79;
        let alias = encode_via6(&pool, site, DEST_V4);
        for (proto, reply) in [
            (VnProto::Tcp, false),
            (VnProto::Udp, false),
            (VnProto::Icmp, false),
            (VnProto::Icmp, true),
        ] {
            let raw = packet_v6(
                initiator,
                alias,
                proto,
                segment(proto, IpVersion::V6, reply),
            );
            let (decoded_site, translated) =
                translate_via6_to_ipv4(&raw, &pool, SOURCE_V4).unwrap();
            assert_eq!(decoded_site, site);
            let parsed = parse_unicast_l3_packet(&translated).unwrap();
            assert_eq!(
                (parsed.src, parsed.dst),
                (IpAddr::V4(SOURCE_V4), IpAddr::V4(DEST_V4))
            );
            assert_eq!(parsed.ttl_or_hop_limit, 42);
            assert_eq!(translated[6] & 0x40, 0x40);
            assert_eq!(ipv4_header_checksum(&translated[..20]), 0);
            let transport_sum = if proto == VnProto::Icmp {
                assert_eq!(parsed.icmp_type, Some(if reply { 0 } else { 8 }));
                ipv4_header_checksum(&translated[20..])
            } else {
                transport_checksum_v4(SOURCE_V4, DEST_V4, proto as u8, &translated[20..])
            };
            assert_eq!(transport_sum, 0);
            let response = packet_v4(
                DEST_V4,
                SOURCE_V4,
                proto,
                segment(proto, IpVersion::V4, reply),
            );
            let translated = translate_ipv4_to_via6(&response, &pool, site, initiator).unwrap();
            let parsed = parse_unicast_l3_packet(&translated).unwrap();
            assert_eq!(
                (parsed.src, parsed.dst),
                (IpAddr::V6(alias), IpAddr::V6(initiator))
            );
            assert_eq!(
                parsed.icmp_type,
                (proto == VnProto::Icmp).then_some(if reply { 129 } else { 128 })
            );
            assert_eq!(
                transport_checksum_v6(alias, initiator, ipv6_next(proto), &translated[40..]),
                0
            );
            assert_eq!((translated[0] << 4) | (translated[1] >> 4), 0xa2);
        }
    }

    #[test]
    fn icmp_errors_keep_the_translated_quote_and_pmtu() {
        let pool = pool();
        let initiator = addresses_v6().0;
        let site = 7;
        let mut udp = vec![0; 1300];
        udp[..4].copy_from_slice(&[0x12, 0x34, 0, 53]);
        udp[4..6].copy_from_slice(&1300u16.to_be_bytes());
        let original = packet_v4(SOURCE_V4, DEST_V4, VnProto::Udp, udp.clone());
        assert_eq!(
            parse_unicast_l3_packet(&original),
            Err(PacketDropReason::TooLarge)
        );
        for (kind, code, new_kind, new_code) in [(3, 3, 1, 4), (11, 0, 3, 0)] {
            let mut msg = vec![kind, code, 0, 0, 0, 0, 0, 0];
            msg.extend_from_slice(&original[..28]); // only IP and the first eight transport bytes
            let raw = packet_v4(DEST_V4, SOURCE_V4, VnProto::Icmp, msg);
            let translated = translate_ipv4_to_via6(&raw, &pool, site, initiator).unwrap();
            let error = parse_unicast_l3_packet(&translated).unwrap();
            assert_eq!(
                (error.icmp_type, error.icmp_code),
                (Some(new_kind), Some(new_code))
            );
            let quote = error.icmp_embedded_5tuple.unwrap();
            let alias = encode_via6(&pool, site, DEST_V4);
            assert_eq!(
                (quote.src, quote.dst),
                (IpAddr::V6(initiator), IpAddr::V6(alias))
            );
            assert_eq!((quote.src_port, quote.dst_port), (Some(0x1234), Some(53)));
            assert_eq!(
                transport_checksum_v6(alias, initiator, 58, &translated[40..]),
                0
            );
            let with_v6_checksum = packet_v6(initiator, alias, VnProto::Udp, udp.clone());
            assert_eq!(&translated[94..96], &with_v6_checksum[46..48]);
        }
        let response = build_icmp_packet_too_big(&original, DEST_V4.into(), VN_MTU).unwrap();
        let error = parse_unicast_l3_packet(&response).unwrap();
        assert_eq!((error.icmp_type, error.icmp_code), (Some(3), Some(4)));
        assert_eq!(&response[26..28], &VN_MTU.to_be_bytes());
        assert!(error.icmp_embedded_5tuple.is_some());
        assert_eq!(ipv4_header_checksum(&response[20..]), 0);
        let (src, dst) = addresses_v6();
        let original_v6 = packet_v6(src, dst, VnProto::Udp, udp);
        let response = build_icmp_packet_too_big(&original_v6, dst.into(), VN_MTU).unwrap();
        let error = parse_unicast_l3_packet(&response).unwrap();
        assert_eq!(response.len(), usize::from(VN_MTU));
        assert_eq!(error.icmp_type, Some(2));
        assert_eq!(&response[44..48], &u32::from(VN_MTU).to_be_bytes());
        assert_eq!(transport_checksum_v6(dst, src, 58, &response[40..]), 0);
    }

    #[test]
    fn via6_translation_enforces_output_mtu_in_both_directions() {
        let pool = pool();
        let initiator = addresses_v6().0;
        let alias = encode_via6(&pool, 7, DEST_V4);
        for extra in [0, 1] {
            let mut segment = segment(VnProto::Tcp, IpVersion::V4, false);
            segment.resize(1240 + extra, 0);
            let raw = packet_v4(DEST_V4, SOURCE_V4, VnProto::Tcp, segment.clone());
            let result = translate_ipv4_to_via6(&raw, &pool, 7, initiator).map(|raw| raw.len());
            assert_eq!(
                result,
                if extra == 0 {
                    Ok(1280)
                } else {
                    Err(PacketDropReason::PacketTooBig { mtu: 1260 })
                }
            );
            segment.resize(1240 + extra, 0);
            let raw = packet_v6(initiator, alias, VnProto::Tcp, segment);
            let result = translate_via6_to_ipv4(&raw, &pool, SOURCE_V4).map(|(_, raw)| raw.len());
            assert_eq!(
                result,
                if extra == 0 {
                    Ok(1260)
                } else {
                    Err(PacketDropReason::PacketTooBig { mtu: 1280 })
                }
            );
        }
    }

    #[test]
    fn translates_both_pmtu_errors_with_the_original_flow_in_the_quote() {
        let pool = pool();
        let initiator = addresses_v6().0;
        let site = 7;
        let alias = encode_via6(&pool, site, DEST_V4);
        let mut udp = vec![0; 1260];
        udp[..4].copy_from_slice(&[0x12, 0x34, 0, 53]);
        udp[4..6].copy_from_slice(&1260u16.to_be_bytes());
        let request = packet_v4(SOURCE_V4, DEST_V4, VnProto::Udp, udp.clone());
        let error = build_icmp_packet_too_big(&request, DEST_V4.into(), 1200).unwrap();
        let translated = translate_ipv4_to_via6(&error, &pool, site, initiator).unwrap();
        let parsed = parse_unicast_l3_packet(&translated).unwrap();
        assert_eq!((parsed.icmp_type, parsed.icmp_code), (Some(2), Some(0)));
        assert_eq!(&translated[44..48], &1280u32.to_be_bytes());
        let quote = parsed.icmp_embedded_5tuple.unwrap();
        assert_eq!(
            (quote.src, quote.dst),
            (IpAddr::V6(initiator), IpAddr::V6(alias))
        );

        let reply = packet_v6(alias, initiator, VnProto::Udp, udp.clone());
        let error = build_icmp_packet_too_big(&reply, initiator.into(), 1280).unwrap();
        let (decoded_site, translated) = translate_via6_to_ipv4(&error, &pool, SOURCE_V4).unwrap();
        assert_eq!(decoded_site, site);
        let parsed = parse_unicast_l3_packet(&translated).unwrap();
        assert_eq!((parsed.icmp_type, parsed.icmp_code), (Some(3), Some(4)));
        assert_eq!(&translated[26..28], &1260u16.to_be_bytes());
        let quote = parsed.icmp_embedded_5tuple.unwrap();
        assert_eq!(
            (quote.src, quote.dst),
            (IpAddr::V4(DEST_V4), IpAddr::V4(SOURCE_V4))
        );
        assert_eq!((quote.src_port, quote.dst_port), (Some(0x1234), Some(53)));
        let expected = packet_v4(DEST_V4, SOURCE_V4, VnProto::Udp, udp);
        assert_eq!(&translated[54..56], &expected[26..28]);
    }
}

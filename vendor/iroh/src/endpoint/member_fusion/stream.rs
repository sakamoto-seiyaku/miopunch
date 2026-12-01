//! Shared member stream tags.
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum StreamKind {
    Business,
    Maintenance,
    UdpPlan,
    UdpTraversal,
    UdpImprovement,
    UdpMaintenance,
    DirectTraversal,
    DirectTraversalIpv6,
    PathRepair,
    Relay,
    BusinessControl,
}

impl StreamKind {
    pub(super) async fn write_prefix(self, send: &mut SendStream, priority: i32) -> io::Result<()> {
        if priority != 0 {
            send.set_priority(priority).map_err(io::Error::other)?;
        }
        send.write_all(&[self as u8]).await.map_err(io::Error::other)
    }

    pub(super) fn automatically_improves_path(self) -> bool {
        matches!(self, Self::UdpImprovement | Self::UdpMaintenance)
    }

    pub(super) fn udp_kind(kind: u8) -> Option<Self> {
        [
            Self::UdpPlan,
            Self::UdpTraversal,
            Self::UdpImprovement,
            Self::UdpMaintenance,
        ]
        .into_iter()
        .find(|value| *value as u8 == kind)
    }

    pub(super) fn dispatched_kind(kind: u8) -> io::Result<Self> {
        match kind {
            0 => Ok(Self::Business),
            1 => Ok(Self::Maintenance),
            tag if tag == Self::Relay as u8 => Ok(Self::Relay),
            tag if tag == Self::BusinessControl as u8 => Ok(Self::BusinessControl),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }
}

pub(super) async fn read_stream_kind(recv: &mut RecvStream) -> io::Result<u8> {
    let mut header = [0];
    recv.read_exact(&mut header)
        .await
        .map_err(io::Error::other)?;
    Ok(header[0])
}

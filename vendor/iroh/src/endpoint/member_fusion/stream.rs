//! Shared member stream tags.
use super::{Activity, Arc, RecvStream, SendStream, io};
use super::activity::ActivityLease;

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

/// The two halves of one member stream and its local activity lease, if any.
#[derive(Debug)]
pub struct MemberStream {
    send: SendStream,
    pub(super) recv: RecvStream,
    kind: StreamKind,
    _lease: Option<ActivityLease>,
    deferred_business: Option<Arc<Activity>>,
}

impl MemberStream {
    pub(super) fn new(
        send: SendStream,
        recv: RecvStream,
        kind: StreamKind,
        activity: &Arc<Activity>,
        defer_business: bool,
    ) -> io::Result<Self> {
        let deferred_business = (kind == StreamKind::Business && defer_business).then(|| activity.clone());
        let lease = match kind {
            StreamKind::Business if !defer_business => Some(activity.lease_business(&send, None)?),
            StreamKind::Maintenance => activity.lease_maintenance(&send)?,
            StreamKind::BusinessControl => {
                send.mark_member_control().map_err(io::Error::other)?;
                send.set_priority(2).map_err(io::Error::other)?;
                None
            }
            _ => None,
        };
        Ok(Self {
            send,
            recv,
            kind,
            _lease: lease,
            deferred_business,
        })
    }

    /// Register the default one-stream business after classifying its service.
    #[doc(hidden)]
    pub fn claim_business(&mut self) -> io::Result<()> {
        self.claim(None)
    }

    /// Share a business slot with other simultaneously held carriers for this channel.
    #[doc(hidden)]
    pub fn claim_paired_business(&mut self, service: u8, id: [u8; 16]) -> io::Result<()> {
        self.claim(Some((service, id)))
    }

    fn claim(&mut self, channel: Option<(u8, [u8; 16])>) -> io::Result<()> {
        let activity = self.deferred_business.take().ok_or(io::ErrorKind::InvalidInput)?;
        self._lease = Some(activity.lease_business(&self.send, channel)?);
        Ok(())
    }

    /// Whether the stream belongs to the member relay transport.
    pub fn is_relay(&self) -> bool {
        self.kind == StreamKind::Relay
    }

    /// Whether this is the auxiliary control half of an application channel.
    pub fn is_business_control(&self) -> bool {
        self.kind == StreamKind::BusinessControl
    }

    /// Whether this stream has the ordinary business activity tag.
    pub fn is_business(&self) -> bool {
        self.kind == StreamKind::Business
    }
    /// Independently cancel or observe only this stream.
    pub fn control(&self) -> noq::StreamControl {
        self.send.control()
    }

    /// Access the original QUIC stream halves for this service.
    pub fn streams(&mut self) -> (&mut SendStream, &mut RecvStream) {
        (&mut self.send, &mut self.recv)
    }

    /// Separate transport halves while retaining a stream activity owner.
    pub fn into_parts(self) -> (SendStream, RecvStream, MemberStreamLease) {
        (
            self.send,
            self.recv,
            MemberStreamLease {
                _lease: self._lease,
            },
        )
    }
}

/// Holds a business or maintenance scope after its stream halves are separated.
#[derive(Debug)]
pub struct MemberStreamLease {
    _lease: Option<ActivityLease>,
}

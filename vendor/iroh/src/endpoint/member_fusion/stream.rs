//! Shared member stream tags.
use super::activity::ActivityLease;
use super::{Activity, Arc, Connection, RecvStream, SendStream, io};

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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Admission {
    Ordinary,
    Maintenance,
    Pairing,
}

impl StreamKind {
    pub(super) fn admission(self) -> Admission {
        match self {
            Self::BusinessControl => Admission::Pairing,
            Self::Maintenance => Admission::Maintenance,
            _ => Admission::Ordinary,
        }
    }

    pub(super) async fn open_bi(
        self,
        conn: &Connection,
        paired: bool,
    ) -> io::Result<(SendStream, RecvStream)> {
        match self.admission() {
            Admission::Ordinary if self == Self::Business => conn.open_member_data(paired).await,
            Admission::Ordinary => conn.open_member_bi().await,
            Admission::Maintenance => conn.open_member_maintenance().await,
            Admission::Pairing => conn.open_bi().await,
        }
        .map_err(io::Error::other)
    }

    pub(super) async fn write_prefix(self, send: &mut SendStream, priority: i32) -> io::Result<()> {
        if priority != 0 {
            send.set_priority(priority).map_err(io::Error::other)?;
        }
        send.write_all(&[self as u8])
            .await
            .map_err(io::Error::other)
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

/// An unfinished header or pair is reset, never implicitly FINished by SendStream::drop.
#[derive(Debug)]
pub(super) struct OpeningFence {
    control: Option<noq::StreamControl>,
    code: noq::VarInt,
}

impl OpeningFence {
    pub(super) fn new(send: &SendStream) -> Self {
        Self {
            control: Some(send.control()),
            code: 0u32.into(),
        }
    }

    pub(super) fn disarm(&mut self) {
        self.control = None;
    }
}

impl Drop for OpeningFence {
    fn drop(&mut self) {
        if let Some(control) = &self.control {
            control.abort(self.code);
        }
    }
}

/// The two halves of one member stream and its local activity lease, if any.
#[derive(Debug)]
pub struct MemberStream {
    opening: OpeningFence,
    send: SendStream,
    pub(super) recv: RecvStream,
    kind: StreamKind,
    _lease: Option<ActivityLease>,
    deferred_business: Option<Arc<Activity>>,
}

impl MemberStream {
    pub(super) fn new(
        opening: OpeningFence,
        send: SendStream,
        recv: RecvStream,
        kind: StreamKind,
        activity: &Arc<Activity>,
        defer_business: bool,
    ) -> io::Result<Self> {
        let mut stream = Self {
            opening,
            send,
            recv,
            kind,
            _lease: None,
            deferred_business: (kind == StreamKind::Business && defer_business)
                .then(|| activity.clone()),
        };
        stream._lease = match kind {
            StreamKind::Business if !defer_business => {
                Some(activity.lease_business(&stream.send, None)?)
            }
            StreamKind::Maintenance => activity.lease_maintenance(&stream.send)?,
            StreamKind::BusinessControl => {
                stream
                    .send
                    .mark_member_control()
                    .map_err(io::Error::other)?;
                stream.send.set_priority(2).map_err(io::Error::other)?;
                None
            }
            _ => None,
        };
        Ok(stream)
    }

    /// Keep a not-yet-open application stream fenced across handoffs and cancellation.
    #[doc(hidden)]
    pub fn fence_opening(&mut self, code: noq::VarInt) {
        self.opening.control = Some(self.send.control());
        self.opening.code = code;
    }

    /// Transfer responsibility from the opening handshake to the live service.
    #[doc(hidden)]
    pub fn finish_opening(&mut self) {
        self.opening.disarm();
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
        let activity = self
            .deferred_business
            .take()
            .ok_or(io::ErrorKind::InvalidInput)?;
        self._lease = Some(activity.lease_business(&self.send, channel)?);
        Ok(())
    }

    /// Whether the stream belongs to the member relay transport.
    pub fn is_relay(&self) -> bool {
        self.kind == StreamKind::Relay
    }

    /// Whether this stream carries maintenance without a business lease.
    pub fn is_maintenance(&self) -> bool {
        self.kind.admission() == Admission::Maintenance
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
    pub fn into_parts(mut self) -> (SendStream, RecvStream, MemberStreamLease) {
        self.finish_opening();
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

#[cfg(test)]
mod tests {
    use super::{Admission, StreamKind};

    #[test]
    fn wire_kinds_select_distinct_member_admission_lanes() {
        for (kind, lane) in [
            (StreamKind::Business, Admission::Ordinary),
            (StreamKind::Relay, Admission::Ordinary),
            (StreamKind::Maintenance, Admission::Maintenance),
            (StreamKind::BusinessControl, Admission::Pairing),
        ] {
            assert_eq!(
                StreamKind::dispatched_kind(kind as u8).unwrap().admission(),
                lane
            );
        }
    }
}

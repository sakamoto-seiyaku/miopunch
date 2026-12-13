//! Pair each carrier attempt and admit replacements to the original business channel.
use iroh::endpoint::{
    Connection, MemberConnection, MemberStream, MemberStreamLease, RecvStream, SendStream,
    StreamControl, StreamId, VarInt,
};
use std::{
    collections::BTreeMap,
    io,
    sync::{Arc, Mutex},
};
use tokio::sync::{mpsc, oneshot};

use crate::{
    data_stream::DataStream,
    forwarding::{ChannelOrigin, ChannelReady, ChannelRequest},
    member_service::MemberService,
    transport_flow::{self, FlowEnd},
};

pub(crate) const END_CHANNEL: u32 = 1;
pub const REPLACE_CARRIER: u32 = 2;
pub(crate) const RECOVERY_EXPIRED: u32 = 3;

/// Fence both halves before dropping QUIC streams: a dropped SendStream
/// would otherwise send FIN, even when the carrier never finished opening.
pub(crate) struct CarrierFence {
    pub(crate) data: StreamControl,
    pub(crate) control: StreamControl,
    drop_code: Option<u32>,
}

impl CarrierFence {
    fn new(data: StreamControl, control: StreamControl, code: u32) -> Self {
        Self {
            data,
            control,
            drop_code: Some(code),
        }
    }

    pub(crate) fn abort(&mut self, code: u32) {
        self.data.abort(code.into());
        self.control.abort(code.into());
        self.disarm();
    }

    pub(crate) fn disarm(&mut self) {
        self.drop_code = None;
    }
}

impl Drop for CarrierFence {
    fn drop(&mut self) {
        if let Some(code) = self.drop_code {
            self.abort(code);
        }
    }
}

struct OpeningStreamFence {
    stream: StreamControl,
    drop_code: Option<u32>,
}

impl OpeningStreamFence {
    fn new(stream: StreamControl, code: u32) -> Self {
        Self {
            stream,
            drop_code: Some(code),
        }
    }

    fn disarm(&mut self) {
        self.drop_code = None;
    }
}

impl Drop for OpeningStreamFence {
    fn drop(&mut self) {
        if let Some(code) = self.drop_code {
            self.stream.abort(code.into());
        }
    }
}

/// The host can observe or stop this pair, but cannot take its streams,
/// prolong the activity lease, or close the shared member session.
#[derive(Debug)]
pub struct ChannelHandle {
    member: MemberConnection,
    data: StreamControl,
    control: StreamControl,
    data_id: StreamId,
    control_id: u64,
}

impl ChannelHandle {
    pub fn data_id(&self) -> StreamId {
        self.data_id
    }

    pub fn control_id(&self) -> u64 {
        self.control_id
    }

    pub fn abort(&self, code: VarInt) {
        // Zero means an unclassified transport loss on the paired wire.
        let code = if code == 0u32.into() {
            END_CHANNEL.into()
        } else {
            code
        };
        self.control.abort(code);
        self.data.abort(code);
    }

    pub fn peer_stop(&self) -> Option<u64> {
        transport_flow::peer_stop(&self.data, Some(&self.control))
    }

    pub async fn end(&self) -> FlowEnd {
        transport_flow::observe_end(&self.member, &self.data, Some(&self.control)).await
    }

    pub async fn wait_for_drain(&self) {
        let _ = self.data.stopped().await;
    }

    #[cfg(all(not(target_arch = "wasm32"), feature = "nat-lab-test-hooks"))]
    pub fn interrupt_control(&self) {
        self.control.abort(REPLACE_CARRIER.into());
    }
}

/// Only the Open envelope is available outside the core. The byte pump
/// consumes both streams together after Ready.
pub struct OpenControl(DataStream);

impl OpenControl {
    pub async fn read_control<T: serde::de::DeserializeOwned>(&mut self) -> io::Result<T> {
        self.0.read_control().await
    }

    pub(crate) async fn write_control(&mut self, value: &impl serde::Serialize) -> io::Result<()> {
        self.0.write_control(value).await
    }

    pub(crate) fn into_quic_parts(self) -> (SendStream, RecvStream) {
        self.0.into_quic_parts()
    }
}

/// One carrier attempt. The physical origin is authenticated anew even on
/// resume; the retained slot, not the new carrier, owns the logical origin.
pub struct BoundChannel {
    service: MemberService,
    // Drop the fence before the streams, including during Open/Ready.
    pub(crate) fence: CarrierFence,
    pub(crate) data: (SendStream, RecvStream),
    pub control: OpenControl,
    pub attempt: Attempt,
    actual: ChannelOrigin,
    // Scoped terminal streams have no member activity.
    _activity: Option<(MemberStreamLease, MemberStreamLease)>,
}

pub use BoundChannel as ChannelStream;

impl BoundChannel {
    pub async fn open_member(
        connection: &MemberConnection,
        service: MemberService,
        previous: Option<&ChannelRequest>,
    ) -> io::Result<(ChannelHandle, Self, ChannelRequest)> {
        let (pair, request) = MemberPair::open(connection, service, previous).await?;
        let (handle, channel) = pair.bind(connection);
        Ok((handle, channel, request))
    }

    pub fn carrier_origin(&self) -> ChannelOrigin {
        self.actual.clone()
    }

    pub fn open_slot<T>(
        &self,
        request: &ChannelRequest,
    ) -> Result<(ReplacementSlot<T>, mpsc::Receiver<T>), ChannelReady> {
        self.attempt
            .matches(request)
            .map_err(|_| ChannelReady::OpenOutcomeUnknown)?;
        ReplacementSlot::open(self.carrier_origin(), request)
    }

    pub async fn finish_open(mut self, ready: ChannelReady) -> io::Result<()> {
        let code = if matches!(ready, ChannelReady::Connected { attached: false }) {
            REPLACE_CARRIER
        } else {
            END_CHANNEL
        };
        let drained = async {
            self.control.write_control(&ready).await?;
            let (mut send, _recv) = self.control.into_quic_parts();
            send.finish().map_err(io::Error::other)?;
            n0_future::time::timeout(std::time::Duration::from_secs(5), send.stopped())
                .await
                .map_err(io::Error::other)?
                .map_err(io::Error::other)?;
            Ok(())
        }
        .await;
        if drained.is_err() {
            self.fence.abort(code);
        } else {
            self.fence.data.abort(code.into());
            self.fence.disarm();
        }
        drained
    }

    pub(crate) async fn open_tcp(
        self,
        target: std::net::SocketAddr,
        mode: crate::forwarding::TcpMode,
        request: &ChannelRequest,
        deadline: Option<n0_future::time::Instant>,
    ) -> Result<Self, crate::business_channel::ChannelFailure> {
        self.open(
            &crate::forwarding::MemberTcpOpen {
                target,
                channel: request.clone(),
                mode,
            },
            deadline,
            "original business channel ended",
            "forward opening rejected",
        )
        .await
    }

    pub async fn open_notifications(
        self,
        request: &crate::notifications::NotificationsOpen,
        deadline: Option<n0_future::time::Instant>,
    ) -> Result<Self, crate::business_channel::ChannelFailure> {
        if self.service != MemberService::NotificationsChannel || !request.is_supported() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
        }
        self.attempt.matches(&request.channel)?;
        self.open(
            request,
            deadline,
            "original notifications subscription ended",
            "notifications subscription rejected",
        )
        .await
    }

    pub async fn open_terminal(
        self,
        request: &crate::terminal::TerminalRequest,
        deadline: Option<n0_future::time::Instant>,
    ) -> Result<Self, crate::business_channel::ChannelFailure> {
        self.open(
            request,
            deadline,
            "original terminal attachment ended",
            "terminal attachment rejected",
        )
        .await
    }

    pub(crate) async fn open_file(
        self,
        request: &crate::file_transfer::channel::Open,
        deadline: Option<n0_future::time::Instant>,
    ) -> Result<Self, crate::business_channel::ChannelFailure> {
        if self.service != MemberService::FileChannel {
            return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
        }
        self.attempt.matches(&request.request)?;
        self.open(
            request,
            deadline,
            "original file channel ended",
            "file channel rejected",
        )
        .await
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn open_throughput(
        self,
        request: &impl serde::Serialize,
        deadline: Option<n0_future::time::Instant>,
    ) -> Result<Self, crate::business_channel::ChannelFailure> {
        self.open(
            request,
            deadline,
            "original throughput channel ended",
            "throughput channel rejected",
        )
        .await
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn open_clipboard_file(
        self,
        request: &impl serde::Serialize,
        deadline: Option<n0_future::time::Instant>,
    ) -> Result<Self, crate::business_channel::ChannelFailure> {
        self.open(
            request,
            deadline,
            "original clipboard file channel ended",
            "clipboard file channel rejected",
        )
        .await
    }

    async fn open(
        mut self,
        request: &impl serde::Serialize,
        deadline: Option<n0_future::time::Instant>,
        ended: &'static str,
        rejected: &'static str,
    ) -> Result<Self, crate::business_channel::ChannelFailure> {
        use crate::business_channel::{
            OpenBusy, OpenOutcomeUnknown, OpenReceiptLost, RecoveryExpired, opening_io,
        };

        let result: Result<(), crate::business_channel::ChannelFailure> = {
            let handshake = async {
                self.control
                    .write_control(request)
                    .await
                    .map_err(opening_io)?;
                match self
                    .control
                    .read_control::<ChannelReady>()
                    .await
                    .map_err(opening_io)?
                {
                    ChannelReady::Connected { attached: true } => Ok(()),
                    ChannelReady::Connected { attached: false } => {
                        Err(OpenReceiptLost(io::ErrorKind::Interrupted.into()).into())
                    }
                    ChannelReady::Ended => Err(ended.into()),
                    ChannelReady::OpenOutcomeUnknown => Err(OpenOutcomeUnknown.into()),
                    ChannelReady::Busy => Err(OpenBusy.into()),
                    ChannelReady::Rejected => {
                        Err(io::Error::new(io::ErrorKind::PermissionDenied, rejected).into())
                    }
                }
            };
            match deadline {
                Some(at) if at <= n0_future::time::Instant::now() => Err(RecoveryExpired.into()),
                Some(deadline) => n0_future::time::timeout(
                    deadline.saturating_duration_since(n0_future::time::Instant::now()),
                    handshake,
                )
                .await
                .unwrap_or_else(|_| Err(RecoveryExpired.into())),
                None => handshake.await,
            }
        };
        match result {
            Ok(()) if deadline.is_some_and(|at| at <= n0_future::time::Instant::now()) => {
                self.fence.abort(RECOVERY_EXPIRED);
                Err(RecoveryExpired.into())
            }
            Ok(()) => Ok(self),
            Err(error) => {
                if error.is::<RecoveryExpired>() {
                    self.fence.abort(RECOVERY_EXPIRED);
                } else if error.is::<OpenReceiptLost>() {
                    self.fence.abort(REPLACE_CARRIER);
                }
                Err(error)
            }
        }
    }
}

/// Retained by one authorized business object across paired carrier attempts.
/// The caller looks up that object and checks its business identity before reserving.
pub struct ReplacementSlot<T> {
    id: String,
    origin: ChannelOrigin,
    generation: u64,
    sender: mpsc::Sender<T>,
}

/// TCP must report the original target socket's outcome for a duplicate Open.
#[derive(Debug)]
pub enum ReplacementDenied {
    Duplicate,
    Reply(ChannelReady),
}

impl ReplacementDenied {
    pub fn into_ready(self) -> ChannelReady {
        match self {
            Self::Duplicate => ChannelReady::Connected { attached: false },
            Self::Reply(ready) => ready,
        }
    }
}

impl<T> ReplacementSlot<T> {
    pub fn open(
        actual: ChannelOrigin,
        request: &ChannelRequest,
    ) -> Result<(Self, mpsc::Receiver<T>), ChannelReady> {
        if request.resume || request.generation != 0 || actual != request.origin {
            return Err(ChannelReady::OpenOutcomeUnknown);
        }
        let (sender, receiver) = mpsc::channel(1);
        Ok((
            Self {
                id: request.id.clone(),
                origin: actual,
                generation: request.generation,
                sender,
            },
            receiver,
        ))
    }

    /// The business object may be stopped or temporarily block replacement.
    /// Check its refusal after the origin, but before allocating a permit.
    pub fn reserve(
        &mut self,
        request: &ChannelRequest,
        refusal: Option<ChannelReady>,
    ) -> Result<mpsc::OwnedPermit<T>, ReplacementDenied> {
        if self.id != request.id || self.origin != request.origin {
            return Err(ReplacementDenied::Reply(ChannelReady::Rejected));
        }
        if let Some(ready) = refusal {
            return Err(ReplacementDenied::Reply(ready));
        }
        if !request.resume || request.generation <= self.generation {
            return Err(ReplacementDenied::Duplicate);
        }
        let slot = self
            .sender
            .clone()
            .try_reserve_owned()
            .map_err(|error| ReplacementDenied::Reply(unavailable_replacement(error)))?;
        self.generation = request.generation;
        Ok(slot)
    }
}

pub fn unavailable_replacement<T>(error: mpsc::error::TrySendError<T>) -> ChannelReady {
    use tokio::sync::mpsc::error::TrySendError;

    match error {
        TrySendError::Full(_) => ChannelReady::Connected { attached: false },
        TrySendError::Closed(_) => ChannelReady::Ended,
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Attempt {
    id: [u8; 16],
    generation: u64,
    pub(crate) resume: bool,
}

impl Attempt {
    const LEN: usize = 25;

    pub(crate) fn from_request(request: &ChannelRequest) -> io::Result<Self> {
        let mut id = [0; 16];
        hex::decode_to_slice(&request.id, &mut id).map_err(|_| io::ErrorKind::InvalidData)?;
        if hex::encode(id) != request.id || request.resume != (request.generation != 0) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self {
            id,
            generation: request.generation,
            resume: request.resume,
        })
    }

    pub fn matches(self, request: &ChannelRequest) -> io::Result<()> {
        if Self::from_request(request)? != self {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    pub(crate) async fn write(self, send: &mut SendStream) -> io::Result<()> {
        let mut header = [0; Self::LEN];
        header[..16].copy_from_slice(&self.id);
        header[16..24].copy_from_slice(&self.generation.to_be_bytes());
        header[24] = u8::from(self.resume);
        send.write_all(&header).await.map_err(io::Error::other)
    }

    pub(crate) async fn read(recv: &mut RecvStream) -> io::Result<Self> {
        let mut header = [0; Self::LEN];
        recv.read_exact(&mut header)
            .await
            .map_err(io::Error::other)?;
        let generation = u64::from_be_bytes(header[16..24].try_into().unwrap());
        if header[24] != u8::from(generation != 0) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self {
            id: header[..16].try_into().unwrap(),
            generation,
            resume: generation != 0,
        })
    }
}

pub async fn open_scoped_terminal(
    connection: &Connection,
    previous: Option<&ChannelRequest>,
) -> io::Result<(ChannelStream, ChannelRequest)> {
    // A guest has its own authorized terminal connection, not a member
    // session. The first stream retains the terminal request envelope.
    let control = DataStream::open(connection).await?;
    let mut control_fence = OpeningStreamFence::new(control.quic_control(), END_CHANNEL);
    let (mut send, recv) = connection.open_bi().await.map_err(io::Error::other)?;
    let fence = CarrierFence::new(send.control(), control.quic_control(), END_CHANNEL);
    control_fence.disarm();
    let actual = carrier_origin(connection, MemberService::TerminalChannel, send.id())?;
    let request = match previous {
        Some(previous) => previous.next_attempt()?,
        None => ChannelRequest::new(actual.clone()),
    };
    let attempt = Attempt::from_request(&request)?;
    attempt.write(&mut send).await?;
    Ok((
        ChannelStream {
            service: MemberService::TerminalChannel,
            fence,
            data: (send, recv),
            control: OpenControl(control),
            attempt,
            actual,
            _activity: None,
        },
        request,
    ))
}

#[cfg(not(target_arch = "wasm32"))]
pub async fn accept_scoped_terminal(
    connection: &Connection,
    control: DataStream,
    request: &ChannelRequest,
) -> io::Result<ChannelStream> {
    let mut control_fence = OpeningStreamFence::new(control.quic_control(), END_CHANNEL);
    let (send, mut recv) = connection.accept_bi().await.map_err(io::Error::other)?;
    let fence = CarrierFence::new(send.control(), control.quic_control(), END_CHANNEL);
    control_fence.disarm();
    let attempt = Attempt::read(&mut recv).await?;
    attempt.matches(request)?;
    let actual = carrier_origin(connection, MemberService::TerminalChannel, send.id())?;
    Ok(ChannelStream {
        service: MemberService::TerminalChannel,
        fence,
        data: (send, recv),
        control: OpenControl(control),
        attempt,
        actual,
        _activity: None,
    })
}

fn carrier_origin(
    connection: &Connection,
    service: MemberService,
    stream: StreamId,
) -> io::Result<ChannelOrigin> {
    let label: &[u8] = match service {
        MemberService::TerminalChannel => b"miocube-terminal-open",
        MemberService::TcpChannel => b"miocube-forward-open",
        MemberService::FileChannel => b"miocube-file-open",
        MemberService::LinkThroughputChannel => b"miocube-link-throughput-open",
        MemberService::ClipboardFileChannel => b"miocube-clipboard-file-open",
        MemberService::NotificationsChannel => b"miocube-notifications-open",
        _ => return Err(io::ErrorKind::InvalidInput.into()),
    };
    let mut origin = [0; 32];
    connection
        .export_keying_material(&mut origin, label, &[])
        .map_err(|_| io::Error::other("business channel origin unavailable"))?;
    Ok(ChannelOrigin {
        connection: origin,
        stream: stream.into(),
    })
}

pub(crate) struct MemberPair {
    service: MemberService,
    pub(crate) data: MemberStream,
    pub(crate) control: MemberStream,
    attempt: Attempt,
    actual: ChannelOrigin,
}

impl MemberPair {
    fn bind(self, member: &MemberConnection) -> (ChannelHandle, BoundChannel) {
        // Arm before either into_parts disarms its opening fence. There is
        // no await or fallible work while transferring the streams and leases.
        let fence = CarrierFence::new(self.data.control(), self.control.control(), END_CHANNEL);
        let (send, recv, data_lease) = self.data.into_parts();
        let (writer, reader, control_lease) = self.control.into_parts();
        let handle = ChannelHandle {
            member: member.clone(),
            data: fence.data.clone(),
            control: fence.control.clone(),
            data_id: send.id(),
            control_id: writer.id().into(),
        };
        let channel = BoundChannel {
            service: self.service,
            fence,
            data: (send, recv),
            control: OpenControl(DataStream::from_parts(writer, reader)),
            attempt: self.attempt,
            actual: self.actual,
            _activity: Some((data_lease, control_lease)),
        };
        (handle, channel)
    }

    pub(crate) async fn open(
        connection: &MemberConnection,
        service: MemberService,
        previous: Option<&ChannelRequest>,
    ) -> io::Result<(Self, ChannelRequest)> {
        let mut data = connection.open_paired_data(service.send_priority()).await?;
        data.fence_opening(REPLACE_CARRIER.into());
        let actual = carrier_origin(connection.connection(), service, data.streams().0.id())?;
        let request = match previous {
            Some(request) => request.next_attempt()?,
            None => ChannelRequest::new(actual.clone()),
        };
        let attempt = Attempt::from_request(&request)?;
        data.claim_paired_business(service as u8, attempt.id)?;
        let send = data.streams().0;
        let ((), control) = tokio::try_join!(
            async {
                send.write_all(&[service as u8])
                    .await
                    .map_err(io::Error::other)?;
                attempt.write(send).await
            },
            async {
                let mut control = connection.open_business_control().await?;
                control.fence_opening(REPLACE_CARRIER.into());
                let send = control.streams().0;
                send.write_all(&[service as u8])
                    .await
                    .map_err(io::Error::other)?;
                attempt.write(send).await?;
                Ok::<_, io::Error>(control)
            },
        )?;
        Ok((
            Self {
                service,
                data,
                control,
                attempt,
                actual,
            },
            request,
        ))
    }
}

#[cfg(all(not(target_arch = "wasm32"), feature = "nat-lab-test-hooks"))]
#[path = "channel_stream/pairing_fault.rs"]
mod pairing_fault;
#[cfg(all(not(target_arch = "wasm32"), feature = "nat-lab-test-hooks"))]
pub use pairing_fault::PairingFault;

const MAX_INCOMPLETE_PAIRS: usize = 32;

/// Per authenticated connection. Classifiers (including waiting half-pairs)
/// never compete for the handlers serving already classified work.
pub struct MemberIngress<T> {
    ready: std::collections::VecDeque<T>,
}

impl<T> Default for MemberIngress<T> {
    fn default() -> Self {
        Self {
            ready: Default::default(),
        }
    }
}

impl<T> MemberIngress<T> {
    const HANDLERS: usize = 100;

    pub fn can_open(&self, opening: usize) -> bool {
        opening < Self::HANDLERS + 1
    }

    /// Return work for immediate dispatch, queue it, or return the excess
    /// work to its owner to refuse. Maintenance runs on its separate lane.
    pub fn classified(&mut self, work: T, running: usize) -> Result<Option<T>, T> {
        if running < Self::HANDLERS {
            Ok(Some(work))
        } else if self.ready.len() < Self::HANDLERS {
            self.ready.push_back(work);
            Ok(None)
        } else {
            Err(work)
        }
    }

    pub fn handler_finished(&mut self) -> Option<T> {
        self.ready.pop_front()
    }
}

/// First halves are tied to the incoming handler's deadline. A registry is
/// scoped to one authenticated member connection, not to the node or peer.
pub struct Pairings {
    connection: MemberConnection,
    waiting: Mutex<BTreeMap<(u8, Attempt), Waiting>>,
}
struct Waiting {
    control: bool,
    token: Arc<()>,
    stream: oneshot::Sender<MemberStream>,
}

impl Pairings {
    pub fn new(connection: &MemberConnection) -> Self {
        Self {
            connection: connection.clone(),
            waiting: Mutex::default(),
        }
    }

    pub async fn match_stream(
        &self,
        service: MemberService,
        mut stream: MemberStream,
        #[cfg(all(not(target_arch = "wasm32"), feature = "nat-lab-test-hooks"))]
        fault: &PairingFault,
    ) -> io::Result<Option<(ChannelHandle, BoundChannel)>> {
        let attempt = Attempt::read(stream.streams().1).await?;
        let key = (service as u8, attempt);
        let control = stream.is_business_control();
        #[cfg(all(not(target_arch = "wasm32"), feature = "nat-lab-test-hooks"))]
        if service == MemberService::TerminalChannel {
            fault.arrive(attempt, control, &stream).await;
        }
        let token = Arc::new(());
        let partner = {
            let mut waiting = self.waiting.lock().unwrap();
            if let Some(first) = waiting.get(&key) {
                if first.control == control {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                let first = waiting.remove(&key).unwrap();
                first
                    .stream
                    .send(stream)
                    .map_err(|_| io::ErrorKind::ConnectionAborted)?;
                return Ok(None);
            }
            // Incomplete attempts cannot fill all of the connection's incoming
            // handler slots and thereby prevent their own completion.
            if waiting.len() >= MAX_INCOMPLETE_PAIRS {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let (send, receive) = oneshot::channel();
            waiting.insert(
                key,
                Waiting {
                    control,
                    token: token.clone(),
                    stream: send,
                },
            );
            receive
        };
        let _pending = Pending {
            owner: self,
            key,
            token,
        };
        let carrier = stream.control();
        #[cfg(all(not(target_arch = "wasm32"), feature = "nat-lab-test-hooks"))]
        if service == MemberService::TerminalChannel && !control {
            fault.waiting_for_partner(attempt);
        }
        let other = tokio::select! {
            biased;
            _ = stream.streams().1.received_reset() => {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            _ = crate::member_service::stream_end(&carrier) => {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            result = partner => result.map_err(|_| io::ErrorKind::ConnectionAborted)?,
        };
        let (mut data, control) = if control {
            (other, stream)
        } else {
            (stream, other)
        };
        let actual = carrier_origin(self.connection.connection(), service, data.streams().0.id())?;
        data.claim_paired_business(service as u8, attempt.id)?;
        Ok(Some(
            MemberPair {
                service,
                data,
                control,
                attempt,
                actual,
            }
            .bind(&self.connection),
        ))
    }
}

struct Pending<'a> {
    owner: &'a Pairings,
    key: (u8, Attempt),
    token: Arc<()>,
}
impl Drop for Pending<'_> {
    fn drop(&mut self) {
        let mut waiting = self.owner.waiting.lock().unwrap();
        if waiting
            .get(&self.key)
            .is_some_and(|entry| Arc::ptr_eq(&entry.token, &self.token))
        {
            waiting.remove(&self.key);
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod bound_tests {
    use super::*;
    use crate::member_service::{serve_ping, tests::pair_with_receive_window};
    use std::time::Duration;
    use tokio::time::timeout;

    const IO: Duration = Duration::from_secs(3);

    async fn accept(member: &MemberConnection, expected: MemberService) -> MemberStream {
        let incoming = member.incoming_bi().await.unwrap();
        let (service, stream) = MemberService::accept(incoming, IO).await.unwrap();
        assert_eq!(service, expected);
        stream
    }

    async fn bind(
        pairs: &Pairings,
        service: MemberService,
        stream: MemberStream,
    ) -> Option<(ChannelHandle, BoundChannel)> {
        pairs
            .match_stream(
                service,
                stream,
                #[cfg(feature = "nat-lab-test-hooks")]
                &PairingFault::default(),
            )
            .await
            .unwrap()
    }

    async fn receive(
        pairs: &Pairings,
        remote: &MemberConnection,
        service: MemberService,
    ) -> (ChannelHandle, BoundChannel) {
        let first = accept(remote, service).await;
        let second = accept(remote, service).await;
        let (a, b) = tokio::join!(bind(pairs, service, first), bind(pairs, service, second));
        a.xor(b).expect("one delivery per attempt")
    }

    async fn ping(local: &MemberConnection, remote: &MemberConnection) {
        tokio::join!(
            async {
                let mut ping = MemberService::Ping.open(local).await.unwrap();
                let (send, recv) = ping.streams();
                send.write_all(b"PING").await.unwrap();
                send.finish().unwrap();
                assert_eq!(recv.read_to_end(64).await.unwrap(), b"PONG");
            },
            async {
                let ping = accept(remote, MemberService::Ping).await;
                serve_ping(ping, IO).await.unwrap();
            }
        );
    }

    #[test]
    fn classification_does_not_spend_handler_slots() {
        let mut ingress = MemberIngress::default();
        for running in 0..99 {
            assert_eq!(ingress.classified(running, running), Ok(Some(running)));
        }
        assert!(ingress.can_open(1));
        assert_eq!(ingress.classified(99, 99), Ok(Some(99)));
        for i in 0..100 {
            assert_eq!(ingress.classified(i, 100), Ok(None));
        }
        assert_eq!(ingress.classified(100, 100), Err(100));
        assert_eq!(ingress.handler_finished(), Some(0));
    }

    #[tokio::test]
    async fn file_open_waits_for_reconciliation_within_the_first_lost_ready_window() {
        use crate::{
            business_channel::{ChannelContext, ChannelTransport},
            file_transfer::{
                FileError, FileTransport,
                channel::{self, Open, Purpose},
            },
            forwarding::ChannelPolicy,
        };
        use n0_future::time::Instant;

        #[derive(Clone)]
        struct Pair(Arc<ChannelHandle>);
        impl ChannelTransport for Pair {}
        impl FileTransport for Pair {
            fn status(&self) -> serde_json::Value {
                serde_json::Value::Null
            }
            fn abort(&self, code: u32, _: &[u8]) {
                self.0.abort(code.into());
            }
            fn peer_error(&self) -> Option<FileError> {
                None
            }
            async fn closed(&self) {
                self.0.end().await;
            }
        }

        let (client, server, local, remote) = pair_with_receive_window(None).await;
        let pairs = Pairings::new(&remote);
        let service = MemberService::FileChannel;
        let (handle, stream, request) = BoundChannel::open_member(&local, service, None)
            .await
            .unwrap();
        let context = ChannelContext::new(ChannelPolicy { recovery_ms: 1500 }).unwrap();
        let contact = Instant::now() + Duration::from_secs(60);
        let (report, mut dials) = mpsc::unbounded_channel();
        let open = channel::open(
            (Pair(Arc::new(handle)), stream, request),
            context,
            contact,
            Purpose::Transfer,
            move |at, previous| {
                report.send(at).unwrap();
                let local = local.clone();
                async move {
                    let (handle, pair, request) =
                        BoundChannel::open_member(&local, service, Some(&previous)).await?;
                    Ok((Pair(Arc::new(handle)), pair, request))
                }
            },
        );
        let serve = async {
            let (_, mut first) = receive(&pairs, &remote, service).await;
            let _: Open = first.control.read_control().await.unwrap();
            first.fence.abort(REPLACE_CARRIER);
            let at = dials.recv().await.unwrap();
            assert!(at <= Instant::now() + Duration::from_millis(1500));
            let (_, mut second) = receive(&pairs, &remote, service).await;
            let retry: Open = second.control.read_control().await.unwrap();
            assert!(retry.request.resume);
            second
                .control
                .write_control(&ChannelReady::Connected { attached: true })
                .await
                .unwrap();
            // The replacement is Ready but deliberately withholds its snapshot.
            (second, at)
        };
        timeout(IO, async {
            tokio::pin!(open);
            let (_held, at) = tokio::select! {
                pair = serve => pair,
                _ = &mut open => panic!("file opened before peer reconciliation"),
            };
            assert!(matches!(open.await, Err(FileError::Interrupted)));
            assert!(Instant::now() >= at);
        })
        .await
        .unwrap();
        tokio::join!(client.close(), server.close());
    }

    #[tokio::test]
    async fn both_ends_bind_one_business_across_attempts_and_release_it_before_handles() {
        let (client, server, local, remote) = pair_with_receive_window(None).await;
        timeout(IO, async {
            let pairs = Pairings::new(&remote);
            for service in [
                MemberService::FileChannel,
                MemberService::ClipboardFileChannel,
                MemberService::NotificationsChannel,
                MemberService::TcpChannel,
                MemberService::TerminalChannel,
            ] {
                let (out, first, request) = BoundChannel::open_member(&local, service, None)
                    .await
                    .unwrap();
                let (peer, accepted) = receive(&pairs, &remote, service).await;
                assert_eq!(out.data_id(), peer.data_id());
                assert_eq!(out.control_id(), peer.control_id());
                assert_eq!(first.carrier_origin(), request.origin);
                assert_eq!(accepted.carrier_origin(), request.origin);
                let mut forged = request.clone();
                forged.origin.connection[0] ^= 1;
                assert!(matches!(
                    accepted.open_slot::<()>(&forged),
                    Err(ChannelReady::OpenOutcomeUnknown)
                ));
                forged.origin = request.origin.clone();
                forged.origin.stream ^= 4;
                assert!(matches!(
                    accepted.open_slot::<()>(&forged),
                    Err(ChannelReady::OpenOutcomeUnknown)
                ));
                let (mut slot, mut incoming) = accepted.open_slot(&request).unwrap();

                let (next_handle, next, retry) =
                    BoundChannel::open_member(&local, service, Some(&request))
                        .await
                        .unwrap();
                let (next_peer, replacement) = receive(&pairs, &remote, service).await;
                assert_eq!(local.test_business_holders(), (1, 2));
                assert_eq!(remote.test_business_holders(), (1, 2));
                assert_eq!(retry.origin, request.origin);
                assert_eq!(next.carrier_origin(), replacement.carrier_origin());
                assert_ne!(replacement.carrier_origin(), retry.origin);
                assert!(replacement.attempt.matches(&request).is_err());
                assert!(replacement.attempt.matches(&retry).is_ok());
                assert!(matches!(
                    replacement.open_slot::<()>(&retry),
                    Err(ChannelReady::OpenOutcomeUnknown)
                ));
                let mut wrong = retry.clone();
                wrong.id = hex::encode([0x42; 16]);
                assert!(matches!(
                    slot.reserve(&wrong, None),
                    Err(ReplacementDenied::Reply(ChannelReady::Rejected))
                ));
                wrong.id = retry.id.clone();
                wrong.origin = replacement.carrier_origin();
                assert!(matches!(
                    slot.reserve(&wrong, None),
                    Err(ReplacementDenied::Reply(ChannelReady::Rejected))
                ));
                slot.reserve(&retry, None).unwrap().send(replacement);
                assert!(matches!(
                    slot.reserve(&retry, None),
                    Err(ReplacementDenied::Duplicate)
                ));
                let replacement = incoming.try_recv().unwrap();
                assert!(incoming.try_recv().is_err());

                out.abort(REPLACE_CARRIER.into());
                assert_eq!(peer.end().await, FlowEnd::PeerStop(REPLACE_CARRIER.into()));
                drop((first, accepted));
                assert_eq!(local.test_business_holders(), (1, 1));
                assert_eq!(remote.test_business_holders(), (1, 1));
                next_peer.abort(0u32.into());
                assert_eq!(
                    next_handle.end().await,
                    FlowEnd::PeerStop(END_CHANNEL.into())
                );
                drop((next, replacement));
                assert_eq!(local.test_business_holders(), (0, 0));
                assert_eq!(remote.test_business_holders(), (0, 0));
                drop((out, peer, next_handle, next_peer));
            }
            ping(&local, &remote).await;
        })
        .await
        .unwrap();
        tokio::join!(client.close(), server.close());
    }

    #[tokio::test]
    async fn cancelling_an_unmatched_stream_resets_only_that_attempt() {
        let (client, server, local, remote) = pair_with_receive_window(None).await;
        timeout(IO, async {
            let service = MemberService::FileChannel;
            let pairs = Pairings::new(&remote);
            let (handle, channel, request) = BoundChannel::open_member(&local, service, None)
                .await
                .unwrap();
            let first = accept(&remote, service).await;
            let delayed = accept(&remote, service).await;
            assert!(
                timeout(Duration::from_millis(50), bind(&pairs, service, first))
                    .await
                    .is_err()
            );
            assert_eq!(
                handle.end().await,
                FlowEnd::PeerStop(REPLACE_CARRIER.into())
            );
            drop((delayed, channel));

            // The cancelled first Open never published an object. Even on
            // this same session its retry cannot create one from scratch.
            let (retry_handle, retry, request) =
                BoundChannel::open_member(&local, service, Some(&request))
                    .await
                    .unwrap();
            let (_peer, accepted) = receive(&pairs, &remote, service).await;
            assert!(matches!(
                accepted.open_slot::<()>(&request),
                Err(ChannelReady::OpenOutcomeUnknown)
            ));
            // Drop before Ready with no explicit abort by either adapter.
            drop(accepted);
            assert_eq!(
                retry_handle.end().await,
                FlowEnd::PeerStop(END_CHANNEL.into())
            );
            drop(retry);
            assert_eq!(local.test_business_holders(), (0, 0));
            assert_eq!(remote.test_business_holders(), (0, 0));
            ping(&local, &remote).await;
        })
        .await
        .unwrap();
        tokio::join!(client.close(), server.close());
    }
}

#[cfg(test)]
mod replacement_tests {
    use super::*;

    fn original() -> ChannelRequest {
        ChannelRequest::new(ChannelOrigin {
            connection: [7; 32],
            stream: 3,
        })
    }

    #[test]
    fn wrong_origin_and_business_refusal_leave_the_attempt_available() {
        let first = original();
        let (mut slot, mut incoming) = ReplacementSlot::open(first.origin.clone(), &first).unwrap();
        let next = first.next_attempt().unwrap();
        let mut wrong = next.clone();
        wrong.origin.connection = [8; 32];
        assert!(matches!(
            slot.reserve(&wrong, Some(ChannelReady::Ended)),
            Err(ReplacementDenied::Reply(ChannelReady::Rejected))
        ));
        assert!(matches!(
            slot.reserve(&next, Some(ChannelReady::Connected { attached: false })),
            Err(ReplacementDenied::Reply(ChannelReady::Connected {
                attached: false
            }))
        ));
        slot.reserve(&next, None).unwrap().send(1);
        assert_eq!(incoming.try_recv().unwrap(), 1);
    }

    #[test]
    fn only_reserving_the_single_slot_advances_the_generation() {
        let first = original();
        let (mut slot, mut incoming) = ReplacementSlot::open(first.origin.clone(), &first).unwrap();
        let next = first.next_attempt().unwrap();
        let later = next.next_attempt().unwrap();

        let permit = slot.reserve(&next, None).unwrap();
        assert!(matches!(
            slot.reserve(&next, None),
            Err(ReplacementDenied::Duplicate)
        ));
        assert!(matches!(
            slot.reserve(&later, None),
            Err(ReplacementDenied::Reply(ChannelReady::Connected {
                attached: false
            }))
        ));
        permit.send("first replacement");
        assert_eq!(incoming.try_recv().unwrap(), "first replacement");
        slot.reserve(&later, None).unwrap().send("next replacement");
        assert_eq!(incoming.try_recv().unwrap(), "next replacement");
        assert!(matches!(
            slot.reserve(&next, None),
            Err(ReplacementDenied::Duplicate)
        ));

        drop(incoming);
        assert!(matches!(
            slot.reserve(&later.next_attempt().unwrap(), None),
            Err(ReplacementDenied::Reply(ChannelReady::Ended))
        ));
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod scoped_terminal_fence_tests {
    use super::*;
    use std::{
        net::{Ipv4Addr, SocketAddrV4},
        time::Duration,
    };

    const TEST_ALPN: &[u8] = b"miocube/scoped-terminal-fence-test/1";

    async fn loopback_pair() -> (iroh::Endpoint, iroh::Endpoint, Connection, Connection) {
        let server = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .clear_ip_transports()
            .bind_addr(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .expect("bind loopback server")
            .alpns(vec![TEST_ALPN.to_vec()])
            .bind()
            .await
            .expect("server bind");
        let client = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .clear_ip_transports()
            .bind_addr(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .expect("bind loopback client")
            .bind()
            .await
            .expect("client bind");
        let addr = server.addr();
        let (client_conn, server_conn) = tokio::join!(client.connect(addr, TEST_ALPN), async {
            let incoming = server.accept().await.expect("incoming");
            incoming.await
        });
        (
            client,
            server,
            client_conn.expect("client connect"),
            server_conn.expect("server accept"),
        )
    }

    #[tokio::test]
    async fn open_scoped_terminal_resets_both_streams_when_failing_before_attempt_write() {
        let (client, server, client_conn, server_conn) = loopback_pair().await;
        let bad_previous = ChannelRequest {
            origin: ChannelOrigin {
                connection: [7u8; 32],
                stream: 1,
            },
            id: "not-valid-hex".to_string(),
            resume: false,
            generation: 0,
        };

        let result = open_scoped_terminal(&client_conn, Some(&bad_previous)).await;
        assert!(result.is_err());

        for _ in 0..2 {
            let (_send, mut recv) =
                tokio::time::timeout(Duration::from_secs(2), server_conn.accept_bi())
                    .await
                    .expect("peer should receive reset stream")
                    .expect("accept_bi");
            let reset = tokio::time::timeout(Duration::from_secs(2), recv.received_reset())
                .await
                .expect("reset frame should arrive")
                .expect("received_reset");
            assert_eq!(reset, Some(END_CHANNEL.into()));
        }

        client.close().await;
        server.close().await;
    }

    #[tokio::test]
    async fn accept_scoped_terminal_resets_both_streams_on_mismatch_and_cancellation() {
        let (client, server, client_conn, server_conn) = loopback_pair().await;
        let expected = ChannelRequest::new(ChannelOrigin {
            connection: [9u8; 32],
            stream: 42,
        });

        // Case 1: Attempt mismatch during accept_scoped_terminal resets both streams.
        let (mut ctrl_send, mut ctrl_recv) = client_conn.open_bi().await.expect("open control");
        ctrl_send.write_all(&[1]).await.expect("prime control");
        let (srv_ctrl_send, mut srv_ctrl_recv) =
            server_conn.accept_bi().await.expect("accept control");
        let mut prime = [0u8; 1];
        srv_ctrl_recv
            .read_exact(&mut prime)
            .await
            .expect("read control prime");
        let srv_control = DataStream::from_parts(srv_ctrl_send, srv_ctrl_recv);

        let (mut data_send, mut data_recv) = client_conn.open_bi().await.expect("open data");
        let wrong_attempt = Attempt {
            id: [0x55; 16],
            generation: 0,
            resume: false,
        };
        wrong_attempt
            .write(&mut data_send)
            .await
            .expect("write mismatched attempt");

        let err = accept_scoped_terminal(&server_conn, srv_control, &expected)
            .await
            .err()
            .expect("mismatched attempt must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), data_recv.received_reset())
                .await
                .expect("data reset timeout")
                .expect("data received_reset"),
            Some(END_CHANNEL.into())
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), ctrl_recv.received_reset())
                .await
                .expect("control reset timeout")
                .expect("control received_reset"),
            Some(END_CHANNEL.into())
        );

        // Case 2: Cancellation while waiting to read Attempt resets both streams.
        let (mut ctrl_send2, mut ctrl_recv2) = client_conn.open_bi().await.expect("open control 2");
        ctrl_send2.write_all(&[2]).await.expect("prime control 2");
        let (srv_ctrl_send2, mut srv_ctrl_recv2) =
            server_conn.accept_bi().await.expect("accept control 2");
        srv_ctrl_recv2
            .read_exact(&mut prime)
            .await
            .expect("read control prime 2");
        let srv_control2 = DataStream::from_parts(srv_ctrl_send2, srv_ctrl_recv2);

        let (mut data_send2, mut data_recv2) = client_conn.open_bi().await.expect("open data 2");
        data_send2
            .write_all(&[0xAA])
            .await
            .expect("partial attempt byte");

        let timed_out = tokio::time::timeout(
            Duration::from_millis(50),
            accept_scoped_terminal(&server_conn, srv_control2, &expected),
        )
        .await;
        assert!(
            timed_out.is_err(),
            "partial attempt should time out and cancel"
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), data_recv2.received_reset())
                .await
                .expect("data2 reset timeout")
                .expect("data2 received_reset"),
            Some(END_CHANNEL.into())
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), ctrl_recv2.received_reset())
                .await
                .expect("control2 reset timeout")
                .expect("control2 received_reset"),
            Some(END_CHANNEL.into())
        );

        client.close().await;
        server.close().await;
    }
}

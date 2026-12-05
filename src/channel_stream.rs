//! Pair the raw QUIC data stream and reserved control stream of one attempt.
use std::io;

use iroh::endpoint::{Connection, MemberConnection, MemberStream, RecvStream, SendStream};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;

use crate::{
    data_stream::DataStream,
    forwarding::{ChannelOrigin, ChannelRequest},
    member_service::MemberService,
};

pub(crate) const END_CHANNEL: u32 = 1;
pub(crate) const REPLACE_CARRIER: u32 = 2;
pub(crate) const RECOVERY_EXPIRED: u32 = 3;

/// Fence both halves before dropping QUIC streams: a dropped SendStream
/// would otherwise send FIN, even when the carrier never finished opening.
pub(crate) struct CarrierFence {
    pub(crate) data: iroh::endpoint::StreamControl,
    pub(crate) control: iroh::endpoint::StreamControl,
    drop_code: Option<u32>,
}

impl CarrierFence {
    pub(crate) fn new(data: iroh::endpoint::StreamControl, control: iroh::endpoint::StreamControl, code: u32) -> Self {
        Self { data, control, drop_code: Some(code) }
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

pub(crate) struct ChannelStream {
    // Drop the fence before the streams, including during Open/Ready.
    pub(crate) fence: CarrierFence,
    pub(crate) data: (SendStream, RecvStream),
    pub(crate) control: DataStream,
    pub(crate) attempt: Attempt,
}

impl ChannelStream {
    pub(crate) fn new(
        data: (SendStream, RecvStream),
        control: DataStream,
        attempt: Attempt,
    ) -> Self {
        let fence = CarrierFence::new(data.0.control(), control.quic_control(), END_CHANNEL);
        Self { fence, data, control, attempt }
    }

    pub(crate) async fn finish_open(
        mut self,
        ready: crate::forwarding::ChannelReady,
    ) -> io::Result<()> {
        use crate::forwarding::ChannelReady;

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
        }.await;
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
            &crate::forwarding::MemberTcpOpen { target, channel: request.clone(), mode },
            deadline,
            "original business channel ended",
            "forward opening rejected",
        ).await
    }

    pub(crate) async fn open_terminal(
        self,
        request: &crate::terminal::TerminalRequest,
        deadline: Option<n0_future::time::Instant>,
    ) -> Result<Self, crate::business_channel::ChannelFailure> {
        self.open(request, deadline, "original terminal attachment ended", "terminal attachment rejected").await
    }

    pub(crate) async fn open_file(
        self,
        request: &crate::file_transfer::channel::Open,
        deadline: Option<n0_future::time::Instant>,
    ) -> Result<Self, crate::business_channel::ChannelFailure> {
        self.open(request, deadline, "original file channel ended", "file channel rejected").await
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) async fn open_throughput(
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
    pub(crate) async fn open_clipboard_file(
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
        use crate::business_channel::{OpenBusy, OpenOutcomeUnknown, OpenReceiptLost, RecoveryExpired, opening_io};
        use crate::forwarding::ChannelReady;

        let handshake = async {
            self.control.write_control(request).await.map_err(opening_io)?;
            match self.control.read_control::<ChannelReady>().await.map_err(opening_io)? {
                ChannelReady::Connected { attached: true } => Ok(()),
                ChannelReady::Connected { attached: false } => {
                    Err(OpenReceiptLost(io::ErrorKind::Interrupted.into()).into())
                }
                ChannelReady::Ended => Err(ended.into()),
                ChannelReady::OpenOutcomeUnknown => Err(OpenOutcomeUnknown.into()),
                ChannelReady::Busy => Err(OpenBusy.into()),
                ChannelReady::Rejected => Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    rejected,
                ).into()),
            }
        };
        let result: Result<(), crate::business_channel::ChannelFailure> = match deadline {
            Some(deadline) => n0_future::time::timeout(
                deadline.saturating_duration_since(n0_future::time::Instant::now()),
                handshake,
            ).await.unwrap_or_else(|_| Err(RecoveryExpired.into())),
            None => handshake.await,
        };
        match result {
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

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn unavailable_replacement<T>(error: tokio::sync::mpsc::error::TrySendError<T>) -> crate::forwarding::ChannelReady {
    use crate::forwarding::ChannelReady;
    use tokio::sync::mpsc::error::TrySendError;

    match error {
        TrySendError::Full(_) => ChannelReady::Connected { attached: false },
        TrySendError::Closed(_) => ChannelReady::Ended,
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Attempt {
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

    pub(crate) fn matches(self, request: &ChannelRequest) -> io::Result<()> {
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

pub(crate) async fn open_scoped_terminal(
    connection: &Connection,
    previous: Option<&ChannelRequest>,
) -> io::Result<(ChannelStream, ChannelRequest)> {
    // A guest has its own authorized terminal connection, not a member
    // session. The first stream retains the terminal request envelope.
    let control = DataStream::open(connection).await?;
    let (mut send, recv) = connection.open_bi().await.map_err(io::Error::other)?;
    let request = match previous {
        Some(previous) => previous.next_attempt()?,
        None => {
            let mut connection_id = [0; 32];
            connection
                .export_keying_material(&mut connection_id, b"miopunch-terminal-open", &[])
                .map_err(|_| io::Error::other("terminal origin unavailable"))?;
            ChannelRequest::new(ChannelOrigin {
                connection: connection_id,
                stream: send.id().into(),
            })
        }
    };
    let attempt = Attempt::from_request(&request)?;
    attempt.write(&mut send).await?;
    Ok((
        ChannelStream::new((send, recv), control, attempt),
        request,
    ))
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn accept_scoped_terminal(
    connection: &Connection,
    control: DataStream,
    request: &ChannelRequest,
) -> io::Result<ChannelStream> {
    let (send, mut recv) = connection.accept_bi().await.map_err(io::Error::other)?;
    let attempt = Attempt::read(&mut recv).await?;
    attempt.matches(request)?;
    Ok(ChannelStream::new((send, recv), control, attempt))
}

pub(crate) struct MemberPair {
    pub(crate) data: MemberStream,
    pub(crate) control: MemberStream,
    pub(crate) attempt: Attempt,
}

impl MemberPair {
    pub(crate) fn origin(
        connection: &MemberConnection,
        service: MemberService,
        stream: u64,
    ) -> io::Result<ChannelOrigin> {
        let label: &[u8] = match service {
            MemberService::TerminalChannel => b"miopunch-terminal-open",
            MemberService::TcpChannel => b"miopunch-forward-open",
            MemberService::FileChannel => b"miopunch-file-open",
            MemberService::LinkThroughputChannel => b"miopunch-link-throughput-open",
            MemberService::ClipboardFileChannel => b"miopunch-clipboard-file-open",
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        };
        let mut origin = [0; 32];
        connection
            .export_keying_material(&mut origin, label, &[])
            .map_err(|_| io::Error::other("business channel origin unavailable"))?;
        Ok(ChannelOrigin {
            connection: origin,
            stream,
        })
    }

    pub(crate) async fn open(
        connection: &MemberConnection,
        service: MemberService,
        previous: Option<&ChannelRequest>,
    ) -> io::Result<(Self, ChannelRequest)> {
        let mut data = connection
            .open_paired_data(service.send_priority())
            .await?;
        data.fence_opening(REPLACE_CARRIER.into());
        let (send, _) = data.streams();
        let request = match previous {
            Some(request) => request.next_attempt()?,
            None => ChannelRequest::new(Self::origin(connection, service, send.id().into())?),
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
                data,
                control,
                attempt,
            },
            request,
        ))
    }
}

#[cfg(all(not(target_arch = "wasm32"), feature = "nat-lab-test-hooks"))]
#[path = "channel_stream/pairing_fault.rs"]
mod pairing_fault;
#[cfg(all(not(target_arch = "wasm32"), feature = "nat-lab-test-hooks"))]
pub(crate) use pairing_fault::PairingFault;

/// First halves are tied to the incoming handler's deadline. A registry is
/// scoped to one authenticated member connection, not to the node or peer.
#[derive(Default)]
pub(crate) struct Pairings(Mutex<BTreeMap<(u8, Attempt), Waiting>>);
struct Waiting {
    control: bool,
    token: Arc<()>,
    stream: oneshot::Sender<MemberStream>,
}

impl Pairings {
    pub(crate) async fn match_stream(
        &self,
        service: MemberService,
        mut stream: MemberStream,
        #[cfg(all(not(target_arch = "wasm32"), feature = "nat-lab-test-hooks"))] fault: &PairingFault,
    ) -> io::Result<Option<MemberPair>> {
        let attempt = Attempt::read(stream.streams().1).await?;
        let key = (service as u8, attempt);
        let control = stream.is_business_control();
        #[cfg(all(not(target_arch = "wasm32"), feature = "nat-lab-test-hooks"))]
        if service == MemberService::TerminalChannel {
            fault.arrive(attempt, control, &stream).await;
        }
        let token = Arc::new(());
        let partner = {
            let mut waiting = self.0.lock().unwrap();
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
            if waiting.len() >= 32 {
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
        data.claim_paired_business(service as u8, attempt.id)?;
        Ok(Some(MemberPair {
            data,
            control,
            attempt,
        }))
    }
}

struct Pending<'a> {
    owner: &'a Pairings,
    key: (u8, Attempt),
    token: Arc<()>,
}
impl Drop for Pending<'_> {
    fn drop(&mut self) {
        let mut waiting = self.owner.0.lock().unwrap();
        if waiting
            .get(&self.key)
            .is_some_and(|entry| Arc::ptr_eq(&entry.token, &self.token))
        {
            waiting.remove(&self.key);
        }
    }
}

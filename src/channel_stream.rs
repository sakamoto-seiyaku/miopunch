//! Pair the raw QUIC data stream and reserved control stream of one attempt.
use std::io;

use iroh::endpoint::{Connection, MemberConnection, MemberStream, RecvStream, SendStream};
#[cfg(not(target_arch = "wasm32"))]
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
#[cfg(not(target_arch = "wasm32"))]
use tokio::sync::oneshot;

use crate::{
    data_stream::DataStream,
    forwarding::{ChannelOrigin, ChannelRequest},
    member_service::MemberService,
};

pub(crate) struct ChannelStream {
    pub(crate) data: (SendStream, RecvStream),
    pub(crate) control: DataStream,
    pub(crate) attempt: Attempt,
}

impl ChannelStream {
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) async fn finish_open(
        mut self,
        ready: crate::forwarding::ChannelReady,
    ) -> io::Result<()> {
        self.control.write_control(&ready).await?;
        let (mut send, _recv) = self.control.into_quic_parts();
        send.finish().map_err(io::Error::other)?;
        n0_future::time::timeout(std::time::Duration::from_secs(5), send.stopped())
            .await
            .map_err(io::Error::other)?
            .map_err(io::Error::other)?;
        Ok(())
    }

    pub(crate) async fn open_tcp(
        mut self,
        target: std::net::SocketAddr,
        request: &ChannelRequest,
    ) -> Result<Self, crate::business_channel::ChannelFailure> {
        use crate::business_channel::{OpenBusy, OpenOutcomeUnknown, OpenReceiptLost, opening_io};
        use crate::forwarding::{Open, ChannelReady};

        self.control.write_control(&Open { target, channel: Some(request.clone()) })
            .await.map_err(opening_io)?;
        match self.control.read_control::<ChannelReady>().await.map_err(opening_io)? {
            ChannelReady::Connected { attached: true } => Ok(self),
            ChannelReady::Connected { attached: false } => Err(OpenReceiptLost(io::ErrorKind::Interrupted.into()).into()),
            ChannelReady::Ended => Err("original business channel ended".into()),
            ChannelReady::OpenOutcomeUnknown => Err(OpenOutcomeUnknown.into()),
            ChannelReady::Busy => Err(OpenBusy.into()),
            ChannelReady::Rejected => Err("forward opening rejected".into()),
        }
    }

    pub(crate) async fn open_terminal(
        mut self,
        request: &crate::terminal::TerminalRequest,
    ) -> Result<Self, crate::business_channel::ChannelFailure> {
        use crate::business_channel::{OpenBusy, OpenOutcomeUnknown, OpenReceiptLost, opening_io};
        use crate::forwarding::ChannelReady;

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
            ChannelReady::Connected { attached: true } => Ok(self),
            ChannelReady::Connected { attached: false } => {
                Err(OpenReceiptLost(io::ErrorKind::Interrupted.into()).into())
            }
            ChannelReady::Ended => Err("original terminal attachment ended".into()),
            ChannelReady::OpenOutcomeUnknown => Err(OpenOutcomeUnknown.into()),
            ChannelReady::Busy => Err(OpenBusy.into()),
            ChannelReady::Rejected => Err("terminal attachment rejected".into()),
        }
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
        ChannelStream {
            data: (send, recv),
            control,
            attempt,
        },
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
    Ok(ChannelStream {
        data: (send, recv),
        control,
        attempt,
    })
}

pub(crate) struct MemberPair {
    pub(crate) data: MemberStream,
    pub(crate) control: MemberStream,
    pub(crate) attempt: Attempt,
}

impl MemberPair {
    // Activity tag, service tag, and Attempt identity only. Payload has no
    // implicit stream credit, regardless of the connection transport params.
    const DATA_PREFIX: u64 = 2 + Attempt::LEN as u64;

    pub(crate) fn origin(
        connection: &MemberConnection,
        service: MemberService,
        stream: u64,
    ) -> io::Result<ChannelOrigin> {
        let label: &[u8] = match service {
            MemberService::TerminalChannel => b"miopunch-terminal-open",
            MemberService::TcpChannel => b"miopunch-forward-open",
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
            .open_bi_with_priority(service.send_priority())
            .await?;
        let send = data.streams().0;
        send.control().configure_member_credit(
            MemberPair::DATA_PREFIX,
            0,
            service == MemberService::TerminalChannel,
        )?;
        let request = match previous {
            Some(request) => request.next_attempt()?,
            None => ChannelRequest::new(Self::origin(connection, service, send.id().into())?),
        };
        let attempt = Attempt::from_request(&request)?;
        let ((), control) = tokio::try_join!(
            async {
                send.write_all(&[service as u8])
                    .await
                    .map_err(io::Error::other)?;
                attempt.write(send).await
            },
            async {
                let mut control = connection.open_business_control().await?;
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

/// First halves are tied to the incoming handler's deadline. A registry is
/// scoped to one authenticated member connection, not to the node or peer.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
pub(crate) struct Pairings(Mutex<BTreeMap<(u8, Attempt), Waiting>>);
#[cfg(not(target_arch = "wasm32"))]
struct Waiting {
    control: bool,
    token: Arc<()>,
    stream: oneshot::Sender<MemberStream>,
}

#[cfg(not(target_arch = "wasm32"))]
impl Pairings {
    pub(crate) async fn match_stream(
        &self,
        service: MemberService,
        mut stream: MemberStream,
    ) -> io::Result<Option<MemberPair>> {
        let attempt = Attempt::read(stream.streams().1).await?;
        let key = (service as u8, attempt);
        let control = stream.is_business_control();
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
        let other = tokio::select! {
            result = partner => result.map_err(|_| io::ErrorKind::ConnectionAborted)?,
            _ = crate::member_service::stream_end(&carrier) => {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
        };
        let (mut data, control) = if control {
            (other, stream)
        } else {
            (stream, other)
        };
        data.streams().0.control().configure_member_credit(
            0,
            MemberPair::DATA_PREFIX,
            service == MemberService::TerminalChannel,
        )?;
        Ok(Some(MemberPair {
            data,
            control,
            attempt,
        }))
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct Pending<'a> {
    owner: &'a Pairings,
    key: (u8, Attempt),
    token: Arc<()>,
}
#[cfg(not(target_arch = "wasm32"))]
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

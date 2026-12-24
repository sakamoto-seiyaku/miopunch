//! The shared member wire used by Native and Browser business streams.
use iroh::endpoint::{
    ControlConnection, ControlMessageFormat, MemberConnection, MemberStream, StreamControl, VarInt,
};
use std::{future::pending, io, time::Duration};

pub const MEMBER_MESSAGE: &[u8] = b"miocube/client-message/1";

/// MioCube member wire. Version 8 requires paired member file streams.
pub const FUSED_MEMBER_ALPN: &[u8] = b"miocube/session/member-fusion/8";

/// Exchange runtime during restricted bootstrap. Native-only peers keep their
/// physical traversal; a Browser peer uses the existing common path preparation.
pub async fn browser_bootstrap(connection: &ControlConnection, browser: bool) -> io::Result<bool> {
    let exchange = if connection.side().is_client() {
        connection.open_control_exchange().await?
    } else {
        connection.accept_control_exchange().await?
    };
    let format = ControlMessageFormat::Fixed { length: 1 };
    exchange.send_message(format, &[u8::from(browser)]).await?;
    exchange.finish_send().await?;
    let remote = exchange.recv_message(format).await?;
    match remote.as_slice() {
        [value @ 0..=1] => Ok(browser || *value == 1),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum MemberService {
    Ping = 0,
    Files = 1,
    Terminal = 2,
    Clipboard = 3,
    TcpForward = 4,
    UdpForward = 5,
    Web = 6,
    DesktopInput = 7,
    TerminalChannel = 8,
    TcpChannel = 9,
    FileChannel = 10,
    DesktopStream = 11,
    LinkThroughput = 12,
    LinkThroughputChannel = 13,
    ClipboardFileChannel = 14,
    DesktopStreamMedia = 15,
    DesktopStreamAudio = 16,
    NotificationsChannel = 17,
}

impl MemberService {
    /// The activity prefix and service tag share one opening deadline. The
    /// service owns its remaining lifetime only after classification succeeds.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) async fn accept(
        incoming: iroh::endpoint::IncomingMemberStream,
        budget: Duration,
    ) -> io::Result<(Self, MemberStream)> {
        n0_future::time::timeout(budget, async {
            Self::classify(incoming.accept_unclassified().await?).await
        })
        .await
        .map_err(|_| io::ErrorKind::TimedOut)?
    }

    pub async fn classify(mut stream: MemberStream) -> io::Result<(Self, MemberStream)> {
        stream.fence_opening(crate::channel_stream::REPLACE_CARRIER.into());
        let control = stream.is_business_control();
        if !control && !stream.is_business() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let (send, recv) = stream.streams();
        let mut tag = [0];
        recv.read_exact(&mut tag).await.map_err(io::Error::other)?;
        let service = Self::from_tag(tag[0]).ok_or(io::ErrorKind::InvalidData)?;
        if control && !service.paired() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let priority = service.send_priority();
        if !control {
            if priority != 0 {
                send.set_priority(priority).map_err(io::Error::other)?;
            }
            if !service.paired() {
                stream.claim_business()?;
                stream.finish_opening();
            }
        }
        Ok((service, stream))
    }

    pub fn from_alpn(alpn: &[u8]) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|service| service.legacy_alpn() == alpn)
    }
    pub(crate) fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            8 => Some(Self::TerminalChannel),
            9 => Some(Self::TcpChannel),
            10 => Some(Self::FileChannel),
            11 => Some(Self::DesktopStream),
            12 => Some(Self::LinkThroughput),
            13 => Some(Self::LinkThroughputChannel),
            14 => Some(Self::ClipboardFileChannel),
            15 => Some(Self::DesktopStreamMedia),
            16 => Some(Self::DesktopStreamAudio),
            17 => Some(Self::NotificationsChannel),
            _ => Self::ALL.into_iter().find(|service| *service as u8 == tag),
        }
    }
    pub async fn open(self, connection: &MemberConnection) -> io::Result<MemberStream> {
        if self == Self::NotificationsChannel {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut stream = connection
            .open_bi_with_priority(self.send_priority())
            .await?;
        stream
            .streams()
            .0
            .write_all(&[self as u8])
            .await
            .map_err(io::Error::other)?;
        Ok(stream)
    }

    pub fn paired(self) -> bool {
        matches!(
            self,
            Self::TerminalChannel
                | Self::TcpChannel
                | Self::FileChannel
                | Self::LinkThroughputChannel
                | Self::ClipboardFileChannel
                | Self::NotificationsChannel
        )
    }

    pub(crate) const fn is_realtime(self) -> bool {
        matches!(
            self,
            Self::DesktopInput
                | Self::DesktopStream
                | Self::DesktopStreamMedia
                | Self::DesktopStreamAudio
        )
    }

    pub(crate) fn send_priority(self) -> i32 {
        match self {
            Self::DesktopStream => 3,
            Self::Ping
            | Self::Terminal
            | Self::DesktopInput
            | Self::TerminalChannel
            | Self::DesktopStreamAudio => 2,
            Self::DesktopStreamMedia => 1,
            Self::Files
            | Self::Clipboard
            | Self::TcpForward
            | Self::UdpForward
            | Self::Web
            | Self::TcpChannel
            | Self::FileChannel
            | Self::LinkThroughput
            | Self::LinkThroughputChannel
            | Self::ClipboardFileChannel
            | Self::NotificationsChannel => 0,
        }
    }

    pub(crate) const ALL: [Self; 8] = [
        Self::Ping,
        Self::Files,
        Self::Terminal,
        Self::Clipboard,
        Self::TcpForward,
        Self::UdpForward,
        Self::Web,
        Self::DesktopInput,
    ];

    pub fn legacy_alpn(self) -> &'static [u8] {
        match self {
            Self::Ping => MEMBER_MESSAGE,
            Self::Files | Self::FileChannel => crate::file_transfer::FILE_ALPN,
            Self::Terminal | Self::TerminalChannel => crate::terminal::TERMINAL_ALPN,
            Self::Clipboard | Self::ClipboardFileChannel => crate::clipboard::CLIPBOARD_ALPN,
            Self::TcpForward | Self::TcpChannel => crate::forwarding::TCP_ALPN,
            Self::UdpForward => crate::forwarding::UDP_ALPN,
            Self::Web => crate::web::WEB_ALPN,
            Self::DesktopInput => b"miocube/desktop-input/1",
            Self::LinkThroughput | Self::LinkThroughputChannel => b"miocube/link-throughput/1",
            Self::DesktopStream => b"miocube/desktop-stream/1",
            Self::DesktopStreamMedia => b"miocube/desktop-stream-media/1",
            Self::DesktopStreamAudio => b"miocube/desktop-stream-audio/1",
            // Internal label only. Not in ALL/from_alpn; never a guest listener.
            Self::NotificationsChannel => b"miocube/notifications/1",
        }
    }
}

/// Poll incoming streams separately from dispatched work on a local executor.
/// Classification must complete pairing before returning work. Timeouts and
/// excess ready items drop only the affected opening (including its fence).
pub async fn receive_members<T, O, H>(
    connection: &MemberConnection,
    budget: Duration,
    mut classify: impl FnMut(iroh::endpoint::IncomingMemberStream) -> O,
    mut dispatch: impl FnMut(T) -> H,
) where
    O: Future<Output = Option<T>>,
    H: Future<Output = ()>,
{
    use futures_util::{StreamExt, stream::FuturesUnordered};

    let mut ingress = crate::channel_stream::MemberIngress::default();
    let mut opening = FuturesUnordered::new();
    let mut handlers = FuturesUnordered::new();
    loop {
        tokio::select! {
            _ = connection.closed() => break,
            _ = handlers.next(), if !handlers.is_empty() => {
                if let Some(work) = ingress.handler_finished() {
                    handlers.push(dispatch(work));
                }
            }
            result = opening.next(), if !opening.is_empty() => {
                if let Some(Ok(Some(work))) = result
                    && let Ok(Some(work)) = ingress.classified(work, handlers.len())
                {
                    handlers.push(dispatch(work));
                }
            }
            result = connection.incoming_bi(), if ingress.can_open(opening.len()) => {
                let Ok(incoming) = result else { break };
                opening.push(n0_future::time::timeout(budget, classify(incoming)));
            }
        }
    }
}

/// Product ping is finite, including its payload and final send acknowledgement.
pub async fn serve_ping(mut stream: MemberStream, budget: Duration) -> io::Result<()> {
    n0_future::time::timeout(budget, async {
        let (send, recv) = stream.streams();
        let request = recv.read_to_end(64).await.map_err(io::Error::other)?;
        crate::member_message::respond(&request, send).await?;
        let _ = send.stopped().await.map_err(io::Error::other)?;
        Ok(())
    })
    .await
    .map_err(|_| io::ErrorKind::TimedOut)?
}

/// A successful acknowledgement of our FIN does not end the reverse direction.
/// Only a peer STOP or loss of the connection ends the enclosing carrier.
pub async fn stream_end(control: &StreamControl) -> Option<VarInt> {
    tokio::select! {
        _ = control.connection_closed() => None,
        stopped = async {
            match control.stopped().await {
                Ok(Some(code)) => Some(code),
                Err(_) => None,
                Ok(None) => pending().await,
            }
        } => stopped,
    }
}

impl From<crate::forwarding::Protocol> for MemberService {
    fn from(protocol: crate::forwarding::Protocol) -> Self {
        match protocol {
            crate::forwarding::Protocol::Tcp => Self::TcpForward,
            crate::forwarding::Protocol::Udp => Self::UdpForward,
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) mod tests {
    use super::*;
    use iroh::endpoint::{
        ControlConfirmation, MemberFusionAdmission, MemberFusionEndpoint, presets,
    };
    use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey, TransportAddr};
    use std::net::Ipv4Addr;
    use tokio::time::timeout;

    const IO: Duration = Duration::from_secs(3);
    const OPEN: Duration = Duration::from_millis(40);

    // These transport fixtures pin both identities; production admission is
    // exercised separately by the mixed Native/Browser service entry point.
    #[derive(Debug)]
    struct Peer(EndpointId);

    impl MemberFusionAdmission for Peer {
        async fn authorize(
            &self,
            connection: &ControlConnection,
        ) -> io::Result<ControlConfirmation> {
            if !self.is_current(connection) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(ControlConfirmation::with_control(|_| {
                Box::pin(async { Ok(()) })
            }))
        }
        fn is_current(&self, connection: &ControlConnection) -> bool {
            connection.remote_id() == self.0
        }
        fn permits_data_path(&self, path: &TransportAddr) -> bool {
            path.is_ip()
        }
    }

    pub(crate) async fn pair_with_receive_window(
        receive_window: Option<u32>,
    ) -> (
        MemberFusionEndpoint,
        MemberFusionEndpoint,
        MemberConnection,
        MemberConnection,
    ) {
        let keys = [SecretKey::generate(), SecretKey::generate()];
        let mut endpoints = Vec::new();
        for side in 0..2 {
            let mut builder = Endpoint::builder(presets::Minimal);
            if let Some(bytes) = receive_window {
                builder = builder.transport_config(
                    iroh::endpoint::QuicTransportConfig::builder()
                        .receive_window(bytes.into())
                        .stream_receive_window(bytes.into())
                        .send_window(256 * 1024)
                        .build(),
                );
            }
            endpoints.push(
                builder
                    .clear_ip_transports()
                    .bind_addr((Ipv4Addr::LOCALHOST, 0))
                    .unwrap()
                    .secret_key(keys[side].clone())
                    .relay_mode(RelayMode::Disabled)
                    .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                    .member_fusion(FUSED_MEMBER_ALPN, Peer(keys[1 - side].public()))
                    .admission_timeout(IO)
                    .bind(IO)
                    .await
                    .unwrap(),
            );
        }
        let server = endpoints.pop().unwrap();
        let client = endpoints.pop().unwrap();
        let (outgoing, incoming) = timeout(IO, async {
            tokio::join!(
                client.connect(EndpointAddr::new(server.id()).with_addrs(server.addr().addrs)),
                server.accept()
            )
        })
        .await
        .unwrap();
        (
            client,
            server,
            outgoing.unwrap(),
            incoming.unwrap().unwrap(),
        )
    }

    #[tokio::test]
    async fn file_pair_dispatches_while_ninety_nine_pings_are_still_running() {
        use crate::channel_stream::{BoundChannel, Pairings};
        let (a, b, client, server) = pair_with_receive_window(None).await;
        let pairs = Pairings::new(&server);
        #[cfg(feature = "nat-lab-test-hooks")]
        let fault = Default::default();
        let (started, mut ready) = tokio::sync::mpsc::unbounded_channel();
        let serving = receive_members(
            &server,
            IO,
            |incoming| async {
                let (service, stream) =
                    MemberService::classify(incoming.accept_unclassified().await.ok()?)
                        .await
                        .ok()?;
                if !service.paired() {
                    return Some((service, Some(stream), None));
                }
                let pair = pairs
                    .match_stream(
                        service,
                        stream,
                        #[cfg(feature = "nat-lab-test-hooks")]
                        &fault,
                    )
                    .await
                    .ok()??;
                Some((service, None, Some(pair)))
            },
            |(service, stream, pair)| {
                let started = started.clone();
                async move {
                    started.send(service).unwrap();
                    pending::<()>().await;
                    drop((stream, pair));
                }
            },
        );
        let run = async {
            let mut held = Vec::new();
            for _ in 0..99 {
                held.push(MemberService::Ping.open(&client).await.unwrap());
                assert_eq!(ready.recv().await, Some(MemberService::Ping));
            }
            let _pair = BoundChannel::open_member(&client, MemberService::FileChannel, None)
                .await
                .unwrap();
            assert_eq!(ready.recv().await, Some(MemberService::FileChannel));
        };
        tokio::select! {
            _ = serving => panic!("member session ended"),
            result = timeout(IO, run) => result.unwrap(),
        }
        tokio::join!(a.close(), b.close());
    }

    #[tokio::test]
    async fn admitted_control_uses_real_credit_while_an_ordinary_receiver_is_parked() {
        let (client_endpoint, server_endpoint, client, server) =
            pair_with_receive_window(Some(96 * 1024)).await;
        let mut ordinary = client.open_bi().await.unwrap();
        let mut remote_ordinary = timeout(IO, server.accept_bi()).await.unwrap().unwrap();
        let bulk = vec![0x5d; 96 * 1024];
        let ordinary_write = ordinary.streams().0.write_all(&bulk);
        tokio::pin!(ordinary_write);
        assert!(
            timeout(OPEN, &mut ordinary_write).await.is_err(),
            "ordinary write must leave the connection control reserve"
        );

        let mut control = timeout(IO, client.open_business_control())
            .await
            .unwrap()
            .unwrap();
        let mut remote_control = timeout(IO, server.accept_bi()).await.unwrap().unwrap();
        assert!(remote_control.is_business_control());
        let bytes = vec![0x3c; 64 * 1024];
        let moved = control.streams().0.write_all(&bytes);
        tokio::pin!(moved);
        assert!(
            timeout(OPEN, &mut moved).await.is_err(),
            "unconsumed control bytes have their own bounded pool"
        );

        let mut observed = vec![0; bytes.len()];
        timeout(IO, async {
            tokio::join!(
                &mut moved,
                remote_control.streams().1.read_exact(&mut observed)
            )
        })
        .await
        .map(|(sent, received)| {
            sent.unwrap();
            received.unwrap();
        })
        .unwrap();
        assert_eq!(observed, bytes);
        assert!(timeout(OPEN, &mut ordinary_write).await.is_err());

        // Restore only the ordinary reader; control did not take, or depend
        // on consuming, the other class's ciphertext window.
        let mut observed = vec![0; bulk.len()];
        timeout(IO, async {
            tokio::join!(
                &mut ordinary_write,
                remote_ordinary.streams().1.read_exact(&mut observed)
            )
        })
        .await
        .map(|(sent, received)| {
            sent.unwrap();
            received.unwrap();
        })
        .unwrap();
        assert_eq!(observed, bulk);
        tokio::join!(client_endpoint.close(), server_endpoint.close());
    }

    #[tokio::test]
    async fn continuous_control_updates_leave_room_for_ordinary_data() {
        let (client_endpoint, server_endpoint, client, server) =
            pair_with_receive_window(Some(96 * 1024)).await;
        let mut control = client.open_business_control().await.unwrap();
        let mut control_peer = server.accept_bi().await.unwrap();
        let mut ordinary = client.open_bi().await.unwrap();
        let mut ordinary_peer = server.accept_bi().await.unwrap();
        let (progress, mut observed) = tokio::sync::watch::channel(0usize);
        let updates = async {
            let send = async {
                let updates = [0x35; 17 * 256];
                loop {
                    control.streams().0.write_all(&updates).await.unwrap();
                }
            };
            let receive = async {
                let mut bytes = [0; 8192];
                loop {
                    let count = control_peer
                        .streams()
                        .1
                        .read(&mut bytes)
                        .await
                        .unwrap()
                        .unwrap();
                    assert!(bytes[..count].iter().all(|&b| b == 0x35));
                    progress.send_modify(|total| *total += count);
                }
            };
            tokio::join!(send, receive)
        };
        let bulk = async {
            let start = *observed
                .wait_for(|count| *count >= 64 * 1024)
                .await
                .unwrap();
            let bytes: Vec<_> = (0..512 * 1024).map(|i| (i % 251) as u8).collect();
            let mut read = vec![0; bytes.len()];
            let (sent, received) = tokio::join!(
                ordinary.streams().0.write_all(&bytes),
                ordinary_peer.streams().1.read_exact(&mut read),
            );
            sent.unwrap();
            received.unwrap();
            assert_eq!(read, bytes);
            assert!(
                *observed.borrow() > start,
                "control and ordinary both advance"
            );
        };
        tokio::select! {
            _ = updates => unreachable!(),
            result = timeout(IO, bulk) => result.expect("ordinary data progresses during a sustained control flood"),
        }
        tokio::join!(client_endpoint.close(), server_endpoint.close());
    }

    #[tokio::test]
    async fn both_senders_prioritize_interaction_over_file_and_member_relay() {
        let (client_endpoint, server_endpoint, client, server) =
            pair_with_receive_window(None).await;
        let mut relay = client.open_relay_bi().await.unwrap();
        let mut remote_relay = server.accept_bi().await.unwrap();
        assert!(remote_relay.is_relay());

        let mut file = MemberService::Files.open(&client).await.unwrap();
        let (_, mut remote_file) = MemberService::accept(server.incoming_bi().await.unwrap(), IO)
            .await
            .unwrap();
        let bulk = relay.streams().0.priority().unwrap();
        assert_eq!(remote_relay.streams().0.priority().unwrap(), bulk);
        assert_eq!(file.streams().0.priority().unwrap(), bulk);
        assert_eq!(remote_file.streams().0.priority().unwrap(), bulk);

        for service in [MemberService::Ping, MemberService::Terminal] {
            let mut interactive = service.open(&client).await.unwrap();
            let (_, mut remote_interactive) =
                MemberService::accept(server.incoming_bi().await.unwrap(), IO)
                    .await
                    .unwrap();
            assert!(interactive.streams().0.priority().unwrap() > bulk);
            assert!(remote_interactive.streams().0.priority().unwrap() > bulk);
        }
        tokio::join!(client_endpoint.close(), server_endpoint.close());
    }

    #[test]
    fn notifications_use_only_a_normal_priority_member_pair() {
        let service = MemberService::from_tag(17).unwrap();
        assert_eq!(service, MemberService::NotificationsChannel);
        assert!(service.paired() && !service.is_realtime());
        assert_eq!(service.send_priority(), 0);
        assert!(MemberService::from_alpn(service.legacy_alpn()).is_none());
    }

    #[tokio::test]
    async fn desktop_stream_channels_enforce_strict_priority_ordering() {
        assert_eq!(
            MemberService::from_tag(16),
            Some(MemberService::DesktopStreamAudio)
        );
        assert!(MemberService::DesktopStream.is_realtime());
        assert!(MemberService::DesktopStreamAudio.is_realtime());
        assert!(MemberService::DesktopStreamMedia.is_realtime());
        assert!(!MemberService::Files.is_realtime());

        let (client_endpoint, server_endpoint, client, server) =
            pair_with_receive_window(None).await;

        let mut control = MemberService::DesktopStream.open(&client).await.unwrap();
        let (control_service, mut remote_control) =
            MemberService::accept(server.incoming_bi().await.unwrap(), IO)
                .await
                .unwrap();
        assert!(control_service == MemberService::DesktopStream);

        let mut audio = MemberService::DesktopStreamAudio
            .open(&client)
            .await
            .unwrap();
        let (audio_service, mut remote_audio) =
            MemberService::accept(server.incoming_bi().await.unwrap(), IO)
                .await
                .unwrap();
        assert!(audio_service == MemberService::DesktopStreamAudio);

        let mut video = MemberService::DesktopStreamMedia
            .open(&client)
            .await
            .unwrap();
        let (video_service, mut remote_video) =
            MemberService::accept(server.incoming_bi().await.unwrap(), IO)
                .await
                .unwrap();
        assert!(video_service == MemberService::DesktopStreamMedia);

        let mut bulk = MemberService::Files.open(&client).await.unwrap();
        let (bulk_service, mut remote_bulk) =
            MemberService::accept(server.incoming_bi().await.unwrap(), IO)
                .await
                .unwrap();
        assert!(bulk_service == MemberService::Files);

        assert_eq!(control.streams().0.priority().unwrap(), 3);
        assert_eq!(remote_control.streams().0.priority().unwrap(), 3);
        assert_eq!(audio.streams().0.priority().unwrap(), 2);
        assert_eq!(remote_audio.streams().0.priority().unwrap(), 2);
        assert_eq!(video.streams().0.priority().unwrap(), 1);
        assert_eq!(remote_video.streams().0.priority().unwrap(), 1);
        assert_eq!(bulk.streams().0.priority().unwrap(), 0);
        assert_eq!(remote_bulk.streams().0.priority().unwrap(), 0);

        tokio::join!(client_endpoint.close(), server_endpoint.close());
    }

    #[tokio::test]
    async fn finished_send_keeps_reverse_open_until_stop_or_connection_loss() {
        let (client_endpoint, server_endpoint, client, server) =
            pair_with_receive_window(None).await;
        let mut outgoing = MemberService::Files.open(&client).await.unwrap();
        let control = outgoing.control();
        let (_, mut incoming) = MemberService::accept(server.incoming_bi().await.unwrap(), IO)
            .await
            .unwrap();
        outgoing.streams().0.write_all(b"request").await.unwrap();
        outgoing.streams().0.finish().unwrap();
        assert_eq!(
            incoming.streams().1.read_to_end(64).await.unwrap(),
            b"request"
        );
        assert_eq!(timeout(IO, control.stopped()).await.unwrap().unwrap(), None);

        let ended = stream_end(&control);
        tokio::pin!(ended);
        assert!(
            timeout(OPEN, &mut ended).await.is_err(),
            "a FIN ACK is not carrier closure"
        );
        incoming
            .streams()
            .0
            .write_all(b"reverse bytes after FIN ACK")
            .await
            .unwrap();
        incoming.streams().0.finish().unwrap();
        assert_eq!(
            outgoing.streams().1.read_to_end(64).await.unwrap(),
            b"reverse bytes after FIN ACK"
        );
        assert!(timeout(OPEN, &mut ended).await.is_err());

        for code in [0u32, 42] {
            let outgoing = MemberService::Files.open(&client).await.unwrap();
            let control = outgoing.control();
            let (_, mut incoming) = MemberService::accept(server.incoming_bi().await.unwrap(), IO)
                .await
                .unwrap();
            incoming.streams().1.stop(code.into()).unwrap();
            assert_eq!(
                timeout(IO, stream_end(&control)).await.unwrap(),
                Some(code.into())
            );
        }

        tokio::join!(client_endpoint.close(), server_endpoint.close());
        assert_eq!(timeout(IO, ended).await.unwrap(), None);
    }

    #[tokio::test]
    async fn incomplete_service_and_ping_expire_without_ending_live_business() {
        let (client_endpoint, server_endpoint, client, server) =
            pair_with_receive_window(None).await;
        let stable = client.stable_id();
        let mut live = MemberService::Files.open(&client).await.unwrap();
        let (_, mut live_incoming) = MemberService::accept(server.incoming_bi().await.unwrap(), IO)
            .await
            .unwrap();

        let incomplete = client.open_bi().await.unwrap();
        let result = MemberService::accept(server.incoming_bi().await.unwrap(), OPEN).await;
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::TimedOut);
        assert!(
            timeout(IO, incomplete.control().stopped())
                .await
                .unwrap()
                .unwrap()
                .is_some()
        );

        let mut incomplete_ping = MemberService::Ping.open(&client).await.unwrap();
        incomplete_ping.streams().0.write_all(b"P").await.unwrap();
        let (service, stream) = MemberService::accept(server.incoming_bi().await.unwrap(), IO)
            .await
            .unwrap();
        assert!(service == MemberService::Ping);
        assert_eq!(
            serve_ping(stream, OPEN).await.unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert!(
            timeout(IO, incomplete_ping.control().stopped())
                .await
                .unwrap()
                .unwrap()
                .is_some()
        );

        let mut ping = MemberService::Ping.open(&client).await.unwrap();
        ping.streams().0.write_all(b"PING").await.unwrap();
        ping.streams().0.finish().unwrap();
        let (service, stream) = MemberService::accept(server.incoming_bi().await.unwrap(), IO)
            .await
            .unwrap();
        assert!(service == MemberService::Ping);
        let (reply, served) = timeout(IO, async {
            tokio::join!(ping.streams().1.read_to_end(64), serve_ping(stream, IO))
        })
        .await
        .unwrap();
        assert_eq!(reply.unwrap(), b"PONG");
        served.unwrap();

        live.streams().0.write_all(b"still").await.unwrap();
        let mut bytes = [0; 5];
        timeout(IO, live_incoming.streams().1.read_exact(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&bytes, b"still");
        live_incoming.streams().0.write_all(b"live").await.unwrap();
        let mut bytes = [0; 4];
        timeout(IO, live.streams().1.read_exact(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&bytes, b"live");
        assert_eq!(client.stable_id(), stable);
        assert!(client.close_reason().is_none());
        tokio::join!(client_endpoint.close(), server_endpoint.close());
    }
}

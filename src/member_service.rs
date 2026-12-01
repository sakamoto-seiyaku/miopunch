//! The shared member wire used by Native and Browser business streams.
use iroh::endpoint::{
    ControlConnection, ControlMessageFormat, MemberConnection, MemberStream,
    StreamControl, VarInt,
};
use std::{future::pending, io, time::Duration};

pub(crate) const MEMBER_MESSAGE: &[u8] = b"miopunch/client-message/1";

/// MioCube member wire. Version 6 negotiates the runtime only when the initial
/// path is a permitted restricted contact carrier.
pub const FUSED_MEMBER_ALPN: &[u8] = b"miopunch/session/member-fusion/6";

/// Exchange runtime during restricted bootstrap. Native-only peers keep their
/// physical traversal; a Browser peer uses the existing common path preparation.
pub(crate) async fn browser_bootstrap(
    connection: &ControlConnection,
    browser: bool,
) -> io::Result<bool> {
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

#[derive(Clone, Copy, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum MemberService {
    Ping = 0,
    Files = 1,
    Terminal = 2,
    Clipboard = 3,
    TcpForward = 4,
    UdpForward = 5,
    Web = 6,
    DesktopInput = 7,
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
            Self::classify(incoming.accept().await?).await
        })
        .await
        .map_err(|_| io::ErrorKind::TimedOut)?
    }

    pub(crate) async fn classify(mut stream: MemberStream) -> io::Result<(Self, MemberStream)> {
        if !stream.is_business() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let (send, recv) = stream.streams();
        let mut tag = [0];
        recv.read_exact(&mut tag).await.map_err(io::Error::other)?;
        let service = Self::from_tag(tag[0]).ok_or(io::ErrorKind::InvalidData)?;
        let priority = service.send_priority();
        if priority != 0 {
            send.set_priority(priority).map_err(io::Error::other)?;
        }
        Ok((service, stream))
    }

    pub(crate) fn from_alpn(alpn: &[u8]) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|service| service.legacy_alpn() == alpn)
    }
    pub(crate) fn from_tag(tag: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|service| *service as u8 == tag)
    }
    pub(crate) async fn open(self, connection: &MemberConnection) -> io::Result<MemberStream> {
        let mut stream = connection.open_bi_with_priority(self.send_priority()).await?;
        stream
            .streams()
            .0
            .write_all(&[self as u8])
            .await
            .map_err(io::Error::other)?;
        Ok(stream)
    }

    fn send_priority(self) -> i32 {
        match self {
            Self::Ping | Self::Terminal | Self::DesktopInput => 1,
            Self::Files | Self::Clipboard | Self::TcpForward | Self::UdpForward | Self::Web => 0,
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

    pub(crate) fn legacy_alpn(self) -> &'static [u8] {
        match self {
            Self::Ping => MEMBER_MESSAGE,
            Self::Files => crate::file_transfer::FILE_ALPN,
            Self::Terminal => crate::terminal::TERMINAL_ALPN,
            Self::Clipboard => crate::clipboard::CLIPBOARD_ALPN,
            Self::TcpForward => crate::forwarding::TCP_ALPN,
            Self::UdpForward => crate::forwarding::UDP_ALPN,
            Self::Web => crate::web::WEB_ALPN,
            Self::DesktopInput => b"miopunch/desktop-input/1",
        }
    }
}

/// Product ping is finite, including its payload and final send acknowledgement.
pub(crate) async fn serve_ping(mut stream: MemberStream, budget: Duration) -> io::Result<()> {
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
pub(crate) async fn stream_end(control: &StreamControl) -> Option<VarInt> {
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
mod tests {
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

    async fn pair() -> (
        MemberFusionEndpoint,
        MemberFusionEndpoint,
        MemberConnection,
        MemberConnection,
    ) {
        let keys = [SecretKey::generate(), SecretKey::generate()];
        let mut endpoints = Vec::new();
        for side in 0..2 {
            endpoints.push(
                Endpoint::builder(presets::Minimal)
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
    async fn both_senders_prioritize_interaction_over_file_and_member_relay() {
        let (client_endpoint, server_endpoint, client, server) = pair().await;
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

    #[tokio::test]
    async fn finished_send_keeps_reverse_open_until_stop_or_connection_loss() {
        let (client_endpoint, server_endpoint, client, server) = pair().await;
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
        let (client_endpoint, server_endpoint, client, server) = pair().await;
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

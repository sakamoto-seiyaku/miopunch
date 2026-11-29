//! The shared member wire used by Native and Browser business streams.
use iroh::endpoint::{ControlConnection, ControlMessageFormat, MemberConnection, MemberStream};
use std::io;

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
}

impl MemberService {
    pub(crate) fn from_alpn(alpn: &[u8]) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|service| service.legacy_alpn() == alpn)
    }
    pub(crate) fn from_tag(tag: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|service| *service as u8 == tag)
    }
    pub(crate) async fn open(self, connection: &MemberConnection) -> io::Result<MemberStream> {
        let mut stream = connection.open_bi().await?;
        stream
            .streams()
            .0
            .write_all(&[self as u8])
            .await
            .map_err(io::Error::other)?;
        Ok(stream)
    }

    pub(crate) const ALL: [Self; 7] = [
        Self::Ping,
        Self::Files,
        Self::Terminal,
        Self::Clipboard,
        Self::TcpForward,
        Self::UdpForward,
        Self::Web,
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
        }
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

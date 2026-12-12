//! Transport observations only. A stop code belongs to its stream's protocol;
//! a connection close carries a separate code and an opaque reason.
use std::{error::Error, io};

use iroh::endpoint::{
    ClosedStream, ConnectionError, MemberConnection, ReadError, ReadExactError, RecvStream,
    ResetError, StoppedError, StreamControl, WriteError,
};
use tokio_util::bytes::Bytes;

const ADMISSION_DENIED: &[u8] = b"member fusion admission denied";
const SUPERSEDED: &[u8] = b"member connection superseded";

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum FlowEnd {
    #[error("peer stopped stream: {0}")]
    PeerStop(u64),
    /// Our send FIN was acknowledged. The reverse direction may still be open.
    #[error("send half finished")]
    ClosedCleanly,
    #[error("end of stream")]
    Eof,
    #[error("closed stream")]
    ClosedStream,
    #[error("member fusion admission denied")]
    AdmissionDenied,
    #[error("member connection superseded")]
    Superseded,
    #[error("connection lost")]
    Lost,
    #[error("connection closed locally")]
    LocallyClosed,
    #[error("connection closed by peer: {code} {reason:?}")]
    ApplicationClosed { code: u64, reason: Bytes },
    #[error("{0}")]
    Unknown(String),
}

pub fn classify_connection_error(error: &ConnectionError) -> FlowEnd {
    match error {
        ConnectionError::ApplicationClosed(close) => {
            let code = close.error_code.into_inner();
            match close.reason.as_ref() {
                ADMISSION_DENIED => FlowEnd::AdmissionDenied,
                SUPERSEDED if code == 0 => FlowEnd::Superseded,
                _ => FlowEnd::ApplicationClosed {
                    code,
                    reason: close.reason.clone(),
                },
            }
        }
        ConnectionError::LocallyClosed => FlowEnd::LocallyClosed,
        ConnectionError::TimedOut
        | ConnectionError::Reset
        | ConnectionError::ConnectionClosed(_)
        | ConnectionError::TransportError(_) => FlowEnd::Lost,
        _ => FlowEnd::Unknown(error.to_string()),
    }
}

pub fn classify_read_error(error: &ReadError) -> FlowEnd {
    match error {
        ReadError::Reset(code) => FlowEnd::PeerStop(code.into_inner()),
        ReadError::ConnectionLost(error) => classify_connection_error(error),
        ReadError::ClosedStream => FlowEnd::ClosedStream,
        _ => FlowEnd::Unknown(error.to_string()),
    }
}

pub fn classify_write_error(error: &WriteError) -> FlowEnd {
    match error {
        WriteError::Stopped(code) => FlowEnd::PeerStop(code.into_inner()),
        WriteError::ConnectionLost(error) => classify_connection_error(error),
        WriteError::ClosedStream => FlowEnd::ClosedStream,
        _ => FlowEnd::Unknown(error.to_string()),
    }
}

/// Accept both raw endpoint errors and the nested IO wrappers used by hosts.
/// Inspect the typed cause first: IO maps a peer STOP to ConnectionReset too.
pub fn classify_error(error: &(dyn Error + 'static)) -> FlowEnd {
    if let Some(end) = error.downcast_ref::<FlowEnd>() {
        return end.clone();
    }
    if let Some(read) = error.downcast_ref::<ReadError>() {
        return classify_read_error(read);
    }
    if let Some(write) = error.downcast_ref::<WriteError>() {
        return classify_write_error(write);
    }
    if let Some(connection) = error.downcast_ref::<ConnectionError>() {
        return classify_connection_error(connection);
    }
    if let Some(exact) = error.downcast_ref::<ReadExactError>() {
        return match exact {
            ReadExactError::FinishedEarly(_) => FlowEnd::Eof,
            ReadExactError::ReadError(read) => classify_read_error(read),
        };
    }
    if let Some(stop) = error.downcast_ref::<StoppedError>() {
        return classify_write_error(&stop.clone().into());
    }
    if let Some(reset) = error.downcast_ref::<ResetError>() {
        return classify_read_error(&reset.clone().into());
    }
    if error.is::<ClosedStream>() {
        return FlowEnd::ClosedStream;
    }
    if let Some(io) = error.downcast_ref::<io::Error>() {
        use io::ErrorKind::{ConnectionReset, TimedOut, UnexpectedEof};

        let cause = io.get_ref().map(|inner| classify_error(inner));
        match (io.kind(), cause) {
            (UnexpectedEof, None | Some(FlowEnd::Unknown(_))) => return FlowEnd::Eof,
            (_, Some(end)) => return end,
            (ConnectionReset | TimedOut, None) => return FlowEnd::Lost,
            _ => {}
        }
    }
    FlowEnd::Unknown(error.to_string())
}

/// Local takeover can precede the old connection's LocallyClosed notification.
pub fn member_end(member: &MemberConnection) -> Option<FlowEnd> {
    if member.was_superseded() {
        Some(FlowEnd::Superseded)
    } else {
        member
            .close_reason()
            .as_ref()
            .map(classify_connection_error)
    }
}

pub fn peer_stop(data: &StreamControl, control: Option<&StreamControl>) -> Option<u64> {
    data.stop_code()
        .or_else(|| control?.stop_code())
        .map(|code| code.into_inner())
}

pub(crate) async fn stopped(stream: &StreamControl) -> FlowEnd {
    match stream.stopped().await {
        Ok(Some(code)) => FlowEnd::PeerStop(code.into_inner()),
        Ok(None) => FlowEnd::ClosedCleanly,
        Err(error) => classify_error(&error),
    }
}

/// No reset can also mean a local stop. Only a read can establish data EOF.
pub(crate) async fn received_reset(stream: &mut RecvStream) -> Option<FlowEnd> {
    match stream.received_reset().await {
        Ok(code) => code.map(|code| FlowEnd::PeerStop(code.into_inner())),
        Err(error) => Some(classify_error(&error)),
    }
}

/// Observe either stream of a pair, without mistaking a FIN ACK for loss
/// of the other half. The session itself is never closed by this observer.
pub async fn observe_end(
    member: &MemberConnection,
    data: &StreamControl,
    control: Option<&StreamControl>,
) -> FlowEnd {
    async fn stream_end(stream: &StreamControl) -> FlowEnd {
        match stopped(stream).await {
            FlowEnd::ClosedCleanly => classify_connection_error(&stream.connection_closed().await),
            end => end,
        }
    }

    let end = match control {
        Some(control) => tokio::select! {
            end = stream_end(data) => end,
            end = stream_end(control) => end,
        },
        None => stream_end(data).await,
    };
    match end {
        FlowEnd::PeerStop(_) | FlowEnd::AdmissionDenied => end,
        _ => member_end(member).unwrap_or(end),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::endpoint::{ApplicationClose, VarInt};

    fn close(code: u32, reason: &'static [u8]) -> ConnectionError {
        ConnectionError::ApplicationClosed(ApplicationClose {
            error_code: code.into(),
            reason: Bytes::from_static(reason),
        })
    }

    #[test]
    fn read_reset_and_write_stop_keep_full_code() {
        for raw in [0, (1u64 << 40) + 1, (1u64 << 62) - 1] {
            let code = VarInt::from_u64(raw).unwrap();
            let read = io::Error::from(ReadError::Reset(code));
            let write = io::Error::from(WriteError::Stopped(code));
            assert_eq!(classify_error(&read), FlowEnd::PeerStop(raw));
            assert_eq!(
                classify_error(&io::Error::other(write)),
                FlowEnd::PeerStop(raw)
            );
            let exact = ReadExactError::ReadError(ReadError::Reset(code));
            assert_eq!(classify_error(&exact), FlowEnd::PeerStop(raw));
        }
    }

    #[test]
    fn admission_and_supersession_are_not_legacy_stop_codes() {
        for (reason, expected) in [
            (
                b"member fusion admission denied".as_slice(),
                FlowEnd::AdmissionDenied,
            ),
            (
                b"member connection superseded".as_slice(),
                FlowEnd::Superseded,
            ),
        ] {
            let error = close(0, reason);
            assert_eq!(classify_connection_error(&error), expected);
            assert_eq!(
                classify_read_error(&ReadError::ConnectionLost(error.clone())),
                expected
            );
            assert_eq!(
                classify_write_error(&WriteError::ConnectionLost(error)),
                expected
            );
        }
        assert_eq!(
            classify_connection_error(&close(1, b"\xfflegacy")),
            FlowEnd::ApplicationClosed {
                code: 1,
                reason: Bytes::from_static(b"\xfflegacy")
            }
        );
    }

    #[test]
    fn loss_closed_stream_and_eof_are_distinct() {
        for cause in [ConnectionError::TimedOut, ConnectionError::Reset] {
            assert_eq!(classify_error(&cause), FlowEnd::Lost);
            assert_eq!(
                classify_error(&StoppedError::ConnectionLost(cause.clone())),
                FlowEnd::Lost
            );
            assert_eq!(
                classify_error(&ResetError::ConnectionLost(cause)),
                FlowEnd::Lost
            );
        }
        assert_eq!(
            classify_error(&ConnectionError::LocallyClosed),
            FlowEnd::LocallyClosed
        );
        assert_eq!(
            classify_error(&ReadError::ClosedStream),
            FlowEnd::ClosedStream
        );
        assert_eq!(
            classify_error(&WriteError::ClosedStream),
            FlowEnd::ClosedStream
        );
        assert_eq!(
            classify_error(&ClosedStream::default()),
            FlowEnd::ClosedStream
        );
        assert_eq!(
            classify_error(&ReadExactError::FinishedEarly(7)),
            FlowEnd::Eof
        );
        assert_eq!(
            classify_error(&io::Error::from(io::ErrorKind::UnexpectedEof)),
            FlowEnd::Eof
        );
    }

    #[test]
    fn unknown_preserves_the_complete_cause() {
        let cause = format!("unrecognized: {}\n原始原因", "x".repeat(4096));
        let error = io::Error::other(io::Error::other(cause.clone()));
        assert_eq!(classify_error(&error), FlowEnd::Unknown(cause));
        let rejected = ReadError::ZeroRttRejected;
        assert_eq!(
            classify_error(&io::Error::from(rejected.clone())),
            FlowEnd::Unknown(rejected.to_string())
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn fin_ack_keeps_observing_until_session_takeover() {
        use crate::member_service::tests::pair_with_receive_window;

        let (client, server, local, remote) = pair_with_receive_window(None).await;
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let mut outgoing = local.open_bi().await.unwrap();
            let mut incoming = remote.accept_bi().await.unwrap();
            let control = outgoing.control();
            outgoing.streams().0.finish().unwrap();
            assert!(
                incoming
                    .streams()
                    .1
                    .read_to_end(64)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(stopped(&control).await, FlowEnd::ClosedCleanly);
            let end = observe_end(&local, &control, None);
            tokio::pin!(end);
            assert!(futures_util::poll!(end.as_mut()).is_pending());
            remote.test_close(0, SUPERSEDED);
            assert_eq!(end.await, FlowEnd::Superseded);
        })
        .await
        .unwrap();
        tokio::join!(client.close(), server.close());
    }
}

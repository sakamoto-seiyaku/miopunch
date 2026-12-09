//! Bounded message exchanges for an explicitly selected existing control wire.

use std::io;

use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::{Connection, RecvStream, SendStream};

/// Framing of one complete application control message.
///
/// This describes the existing wire; it does not expose byte-stream I/O. The
/// library validates the length before allocating or reading the body. The
/// application remains responsible for validating the message's protocol meaning.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum ControlMessageFormat {
    /// A two-byte big-endian length followed by at most `maximum` body bytes.
    LengthPrefixed16 {
        /// Maximum body size, at most 65,535 bytes.
        maximum: usize,
    },
    /// A four-byte big-endian length followed by a bounded body.
    LengthPrefixed32 {
        /// Maximum body size. Chosen by the application protocol, at most u32::MAX.
        maximum: usize,
    },
    /// Exactly `length` bytes, without a length field or FIN.
    Fixed {
        /// The application's exact message size, at most u32::MAX.
        length: usize,
    },
    /// A bounded body terminated by QUIC FIN, with no added framing bytes.
    EndTerminated {
        /// Maximum body size chosen by the application, at most u32::MAX.
        maximum: usize,
    },
}

impl ControlMessageFormat {
    fn maximum(self) -> io::Result<usize> {
        let maximum = match self {
            Self::LengthPrefixed16 { maximum } if maximum <= usize::from(u16::MAX) => maximum,
            Self::LengthPrefixed32 { maximum } => maximum,
            Self::Fixed { length } => length,
            Self::EndTerminated { maximum } => maximum,
            _ => return Err(io::Error::other("invalid control message length bound")),
        };
        if maximum == 0 || maximum > u32::MAX as usize {
            return Err(io::Error::other("invalid control message bound"));
        }
        Ok(maximum)
    }
}

#[derive(Debug)]
pub(super) struct ApplicationControl {
    retired: CancellationToken,
}

impl ApplicationControl {
    pub(super) fn new() -> Self {
        Self {
            retired: CancellationToken::new(),
        }
    }

    pub(super) fn cancel(&self) {
        self.retired.cancel();
    }

    pub(super) async fn open(&self, connection: &Connection) -> io::Result<ControlExchange> {
        let (send, recv) = tokio::select! { biased;
            _ = self.retired.cancelled() => return Err(retired()),
            result = connection.open_bi() => result.map_err(io::Error::other)?,
        };
        Ok(ControlExchange::new(send, recv, self.retired.clone()))
    }

    pub(super) async fn accept(&self, connection: &Connection) -> io::Result<ControlExchange> {
        let (send, recv) = tokio::select! { biased;
            _ = self.retired.cancelled() => return Err(retired()),
            result = connection.accept_bi() => result.map_err(io::Error::other)?,
        };
        Ok(ControlExchange::new(send, recv, self.retired.clone()))
    }
}

fn retired() -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        "application control exchange retired",
    )
}

/// An owned exchange of bounded complete control messages.
///
/// There are no stream/datagram getters, ordinary connection conversions, or
/// AsyncRead/AsyncWrite implementations. Business handoff retires all exchanges
/// from the pending control phase, including ones retained by the application.
#[derive(Debug)]
pub struct ControlExchange {
    stream_id: crate::endpoint::StreamId,
    send: Mutex<Option<SendStream>>,
    recv: Mutex<Option<RecvStream>>,
    retired: CancellationToken,
}

// A single read/write is cancel-safe. Once it reports progress, retain the
// fence across the following awaits until the entire message is complete.
struct MessageDirection<'a, S> {
    stream: &'a mut Option<S>,
    abort: fn(&mut S),
    partial: bool,
}

impl<'a, S> MessageDirection<'a, S> {
    fn new(stream: &'a mut Option<S>, abort: fn(&mut S)) -> io::Result<Self> {
        if stream.is_none() {
            return Err(retired());
        }
        Ok(Self {
            stream,
            abort,
            partial: false,
        })
    }

    fn stream(&mut self) -> io::Result<&mut S> {
        self.stream.as_mut().ok_or_else(retired)
    }

    fn complete<T>(mut self, result: io::Result<T>, end_terminated: bool) -> io::Result<T> {
        self.partial = result.is_err();
        if result.is_ok() && end_terminated {
            self.stream.take();
        }
        result
    }
}

impl<S> Drop for MessageDirection<'_, S> {
    fn drop(&mut self) {
        if self.partial
            && let Some(mut stream) = self.stream.take()
        {
            (self.abort)(&mut stream);
        }
    }
}

impl MessageDirection<'_, SendStream> {
    async fn write_all(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let written = self
                .stream()?
                .write(bytes)
                .await
                .map_err(io::Error::other)?;
            self.partial = true;
            bytes = &bytes[written..];
        }
        Ok(())
    }
}

impl MessageDirection<'_, RecvStream> {
    async fn read(&mut self, bytes: &mut [u8]) -> io::Result<Option<usize>> {
        let read = self.stream()?.read(bytes).await.map_err(io::Error::other)?;
        self.partial |= read.is_some_and(|count| count != 0);
        Ok(read)
    }

    async fn read_exact(&mut self, mut bytes: &mut [u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let read = self
                .read(bytes)
                .await?
                .ok_or(io::ErrorKind::UnexpectedEof)?;
            bytes = &mut bytes[read..];
        }
        Ok(())
    }

    async fn read_to_end(&mut self, maximum: usize) -> io::Result<Vec<u8>> {
        let mut message = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            let remaining = maximum - message.len();
            // After reaching the limit, read one more byte to distinguish FIN
            // from a message that exceeds its bound.
            let capacity = chunk.len().min(remaining.max(1));
            let Some(read) = self.read(&mut chunk[..capacity]).await? else {
                return Ok(message);
            };
            if read > remaining {
                return Err(message_too_long());
            }
            message.try_reserve(read).map_err(io::Error::other)?;
            message.extend_from_slice(&chunk[..read]);
        }
    }
}

fn message_too_long() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "control message exceeds its bound",
    )
}

const CONTROL_ABORT_CODE: noq::VarInt = noq::VarInt::from_u32(1);

fn confirm_send_stop(code: Option<noq::VarInt>) -> io::Result<()> {
    match code {
        // Framed readers often drop `ControlExchange` (or `RecvStream`) after
        // reading the final complete message without reading FIN, which sends
        // `STOP_SENDING(0)`. Treat clean FIN and `STOP_SENDING(0)` as normal
        // completion; only explicit non-zero abort codes fail confirmation.
        None => Ok(()),
        Some(code) if code == noq::VarInt::from_u32(0) => Ok(()),
        Some(code) => Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            format!("peer stopped the control stream with code {code}"),
        )),
    }
}

impl ControlExchange {
    /// Narrow streams already owned by an ordinary caller to bounded messages.
    ///
    /// This does not authenticate or admit a connection. It lets an existing
    /// control implementation share its framing with the restricted interface;
    /// the consumed streams cannot be extracted again.
    pub fn from_streams(send: SendStream, recv: RecvStream) -> Self {
        Self::new(send, recv, CancellationToken::new())
    }

    fn new(send: SendStream, recv: RecvStream, retired: CancellationToken) -> Self {
        Self {
            stream_id: send.id(),
            send: Mutex::new(Some(send)),
            recv: Mutex::new(Some(recv)),
            retired,
        }
    }

    /// Identity of the original private exchange, for continuity diagnostics.
    pub fn id(&self) -> crate::endpoint::StreamId {
        self.stream_id
    }

    #[cfg(not(wasm_browser))]
    pub(in crate::endpoint) async fn send_control(&self) -> io::Result<noq::StreamControl> {
        self.send
            .lock()
            .await
            .as_ref()
            .map(SendStream::control)
            .ok_or_else(retired)
    }

    /// Encode one complete bounded message in the application's existing format.
    /// End-terminated messages also finish this exchange's sending direction.
    /// Cancelling a partial message resets the sending direction.
    pub async fn send_message(
        &self,
        format: ControlMessageFormat,
        message: &[u8],
    ) -> io::Result<()> {
        let maximum = format.maximum()?;
        if message.len() > maximum {
            return Err(message_too_long());
        }
        if matches!(format, ControlMessageFormat::Fixed { length } if message.len() != length) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "control message has the wrong fixed size",
            ));
        }
        let mut guard = self.send.lock().await;
        let mut send = MessageDirection::new(&mut *guard, |send| {
            let _ = send.reset(0u32.into());
        })?;
        let end_terminated = matches!(format, ControlMessageFormat::EndTerminated { .. });
        let work = async {
            match format {
                ControlMessageFormat::LengthPrefixed16 { .. } => {
                    send.write_all(&(message.len() as u16).to_be_bytes())
                        .await?;
                }
                ControlMessageFormat::LengthPrefixed32 { .. } => {
                    send.write_all(&(message.len() as u32).to_be_bytes())
                        .await?;
                }
                _ => {}
            }
            send.write_all(message).await?;
            if end_terminated {
                send.stream()?.finish().map_err(io::Error::other)?;
            }
            Ok(())
        };
        let result = tokio::select! { biased;
            _ = self.retired.cancelled() => Err(retired()),
            result = work => result,
        };
        send.complete(result, end_terminated)
    }

    /// Receive one complete message, checking its bound before reading a body.
    /// Cancelling a partial message stops this exchange's receiving direction.
    pub async fn recv_message(&self, format: ControlMessageFormat) -> io::Result<Vec<u8>> {
        let maximum = format.maximum()?;
        let mut guard = self.recv.lock().await;
        let mut recv = MessageDirection::new(&mut *guard, |recv| {
            // Use a non-zero code so a partial or invalid message abort is
            // distinct from `ControlExchange::drop` / `RecvStream::drop` (0).
            let _ = recv.stop(CONTROL_ABORT_CODE);
        })?;
        let end_terminated = matches!(format, ControlMessageFormat::EndTerminated { .. });
        let work = async {
            let length = match format {
                ControlMessageFormat::LengthPrefixed16 { .. } => {
                    let mut header = [0; 2];
                    recv.read_exact(&mut header).await?;
                    usize::from(u16::from_be_bytes(header))
                }
                ControlMessageFormat::LengthPrefixed32 { .. } => {
                    let mut header = [0; 4];
                    recv.read_exact(&mut header).await?;
                    u32::from_be_bytes(header) as usize
                }
                ControlMessageFormat::Fixed { length } => length,
                ControlMessageFormat::EndTerminated { .. } => {
                    return recv.read_to_end(maximum).await;
                }
            };
            if length > maximum {
                return Err(message_too_long());
            }
            let mut message = Vec::new();
            message
                .try_reserve_exact(length)
                .map_err(io::Error::other)?;
            message.resize(length, 0);
            recv.read_exact(&mut message).await?;
            Ok(message)
        };
        let result = tokio::select! { biased;
            _ = self.retired.cancelled() => Err(retired()),
            result = work => result,
        };
        recv.complete(result, end_terminated)
    }

    /// Finish the sending direction after the application's last complete message.
    pub async fn finish_send(&self) -> io::Result<()> {
        if self.retired.is_cancelled() {
            return Err(retired());
        }
        let mut guard = self.send.lock().await;
        let mut send = guard.take().ok_or_else(retired)?;
        send.finish().map_err(io::Error::other)
    }
    /// Finish complete messages and wait for the peer's transport acknowledgement.
    /// Retirement cancels the wait; no stream capability is exposed.
    pub async fn finish_send_confirmed(&self) -> io::Result<()> {
        if self.retired.is_cancelled() {
            return Err(retired());
        }
        let mut send = self.send.lock().await.take().ok_or_else(retired)?;
        send.finish().map_err(io::Error::other)?;
        tokio::select! {biased;
            _=self.retired.cancelled()=>Err(retired()),
            result=send.stopped()=>confirm_send_stop(result.map_err(io::Error::other)?),
        }
    }

    /// Wait for the peer to finish its sending direction after all expected messages.
    pub async fn recv_finished(&self) -> io::Result<()> {
        if self.retired.is_cancelled() {
            return Err(retired());
        }
        let Some(mut recv) = self.recv.lock().await.take() else {
            return Ok(());
        };
        tokio::select! {biased;
            _=self.retired.cancelled()=>Err(retired()),
            result=recv.read_to_end(0)=>result.map(|_|()).map_err(io::Error::other),
        }
    }
}

impl Drop for ControlExchange {
    fn drop(&mut self) {
        if let Some(mut send) = self.send.get_mut().take() {
            let _ = send.reset(0u32.into());
        }
        if let Some(mut recv) = self.recv.get_mut().take() {
            let _ = recv.stop(0u32.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc};

    use super::*;

    #[test]
    fn only_a_partial_or_failed_message_retires_its_direction() {
        let aborted = Rc::new(Cell::new(false));
        let abort = |state: &mut Rc<Cell<bool>>| state.set(true);
        let mut direction = Some(aborted.clone());

        drop(MessageDirection::new(&mut direction, abort).unwrap());
        assert!(direction.is_some());
        assert!(!aborted.get());

        let mut message = MessageDirection::new(&mut direction, abort).unwrap();
        message.partial = true;
        message.complete(Ok(()), false).unwrap();
        assert!(direction.is_some());
        assert!(!aborted.get());

        let mut message = MessageDirection::new(&mut direction, abort).unwrap();
        message.partial = true;
        drop(message);
        assert!(direction.is_none());
        assert!(aborted.get());
    }

    #[test]
    fn acknowledgement_requires_a_finished_stream_not_a_peer_stop() {
        assert!(confirm_send_stop(None).is_ok());
        assert!(confirm_send_stop(Some(noq::VarInt::from_u32(0))).is_ok());
        let abort_error = confirm_send_stop(Some(CONTROL_ABORT_CODE)).unwrap_err();
        assert_eq!(abort_error.kind(), io::ErrorKind::BrokenPipe);
        let error = confirm_send_stop(Some(7u32.into())).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(error.to_string().contains('7'));
    }
}

//! The Web service's bounded records, shared by Native and Browser clients.
//!
//! A target origin is provider configuration. It grants no member or service
//! permission; the existing signed service ledger remains authoritative.
use crate::{
    data_stream::DataStream,
    service_policy::{Service, ServiceAccess},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use p2panda_core::VerifyingKey;
use serde::{Deserialize, Serialize};
use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

pub const WEB_ALPN: &[u8] = b"miocube/web/1";
pub const MAX_BODY: usize = 8 * 1024 * 1024;
pub const MAX_REQUEST_BODY: usize = 1024 * 1024;
pub const MAX_HEADERS: usize = 32 * 1024;
pub const MAX_SOCKET_MESSAGE: usize = 32 * 1024;
pub const RESPONSE_QUEUE_CAPACITY: usize = 4;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebRequest {
    pub url: String,
    #[serde(default = "get")]
    pub method: String,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default, with = "body_base64")]
    pub body: Vec<u8>,
}
fn get() -> String {
    "GET".into()
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebResponse {
    pub url: String,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    #[serde(with = "body_base64")]
    pub body: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestHead {
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub socket: bool,
}
fn is_false(value: &bool) -> bool {
    !*value
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseHead {
    pub url: String,
    pub status: u16,
    pub headers: Vec<(String, String)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PreviewDisposition<'a> {
    Body,
    /// An unresolved HTTP Location, never permission to navigate directly.
    Redirect {
        location: &'a str,
    },
}

impl ResponseHead {
    /// Classify a completed static-preview response before rendering its body.
    /// The client must resolve Location against this response's URL, check
    /// same origin and redirect history, then ask before using the same provider.
    /// Do not use a redirect head as evidence of a complete response body.
    pub fn preview_disposition(&self) -> io::Result<PreviewDisposition<'_>> {
        if !matches!(self.status, 301 | 302 | 303 | 307 | 308) {
            return Ok(PreviewDisposition::Body);
        }
        let mut locations = self.headers.iter().filter_map(|(name, value)| {
            name.eq_ignore_ascii_case("location")
                .then(|| value.trim_matches([' ', '\t']))
        });
        let location = locations
            .next()
            .filter(|value| !value.is_empty() && !value.chars().any(char::is_control))
            .ok_or_else(|| invalid("missing or invalid Web redirect Location"))?;
        if locations.next().is_some() {
            return Err(invalid("ambiguous Web redirect Location"));
        }
        Ok(PreviewDisposition::Redirect { location })
    }
}

/// One bounded response queue, shared by installed and browser adapters.
/// A slow content reader retains at most four wire chunks in this queue.
pub struct ResponseSlot {
    pub cancel: CancellationToken,
    events: Mutex<mpsc::Receiver<ResponseEvent>>,
    done: AtomicBool,
    joined: Notify,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseEvent {
    Head {
        response: ResponseHead,
    },
    Chunk {
        #[serde(with = "body_base64")]
        body: Vec<u8>,
    },
    Finished,
    Failed,
}

impl ResponseSlot {
    pub fn new(cancel: CancellationToken) -> (Arc<Self>, mpsc::Sender<ResponseEvent>) {
        let (sender, events) = mpsc::channel(RESPONSE_QUEUE_CAPACITY);
        (
            Arc::new(Self {
                cancel,
                events: Mutex::new(events),
                done: AtomicBool::new(false),
                joined: Notify::new(),
            }),
            sender,
        )
    }

    /// Move bounded chunks directly to a binary adapter. None means pending;
    /// terminal events retain the same owner-join fence as the JSON adapter.
    pub async fn read_event(&self) -> Result<Option<ResponseEvent>, String> {
        let event = match self.events.lock().unwrap().try_recv() {
            Ok(event) => event,
            Err(mpsc::error::TryRecvError::Empty) => return Ok(None),
            Err(mpsc::error::TryRecvError::Disconnected) => ResponseEvent::Failed,
        };
        if matches!(event, ResponseEvent::Finished | ResponseEvent::Failed) {
            self.join().await?;
        }
        Ok(Some(event))
    }

    /// The boolean tells the adapter to retire this completed/failed handle.
    pub async fn read(&self) -> (bool, Result<serde_json::Value, String>) {
        match self.read_event().await {
            Ok(Some(event)) => (
                matches!(event, ResponseEvent::Finished | ResponseEvent::Failed),
                Ok(serde_json::json!({"pending":false,"event":event})),
            ),
            Ok(None) => (false, Ok(serde_json::json!({"pending":true}))),
            Err(error) => (false, Err(error)),
        }
    }

    pub fn finish(&self) {
        self.done.store(true, Ordering::Release);
        self.joined.notify_waiters();
    }

    pub async fn cancel_and_join(&self) -> Result<(), String> {
        self.cancel.cancel();
        self.join().await
    }

    async fn join(&self) -> Result<(), String> {
        n0_future::time::timeout(Duration::from_secs(5), async {
            loop {
                let joined = self.joined.notified();
                if self.done.load(Ordering::Acquire) {
                    return;
                }
                joined.await;
            }
        })
        .await
        .map_err(|_| "Web response owner did not finish".to_string())
    }
}

pub fn peer_permitted(access: &ServiceAccess, peer: VerifyingKey) -> bool {
    access.can_contact_service(Service::Web, peer)
}

pub async fn write_head(stream: &mut DataStream, head: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(head)?;
    if bytes.len() > MAX_HEADERS {
        return Err(invalid("Web headers too large"));
    }
    stream.write_chunk(&bytes).await
}
pub async fn read_head<T: serde::de::DeserializeOwned>(stream: &mut DataStream) -> io::Result<T> {
    let bytes = stream.read_chunk().await?;
    if bytes.len() > MAX_HEADERS {
        return Err(invalid("Web headers too large"));
    }
    Ok(serde_json::from_slice(&bytes)?)
}
pub(crate) async fn write_body(
    stream: &mut DataStream,
    body: &[u8],
    maximum: usize,
) -> io::Result<()> {
    if body.len() > maximum {
        return Err(invalid("Web body too large"));
    }
    for chunk in body.chunks(crate::data_stream::CHUNK_BYTES) {
        stream.write_chunk(chunk).await?;
    }
    stream.write_chunk(&[]).await
}
pub async fn read_body(stream: &mut DataStream, maximum: usize) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let chunk = stream.read_chunk().await?;
        if chunk.is_empty() {
            return Ok(body);
        }
        if body.len() + chunk.len() > maximum {
            return Err(invalid("Web body too large"));
        }
        body.extend(chunk);
    }
}
pub async fn request(
    connection: &iroh::endpoint::Connection,
    request: WebRequest,
) -> io::Result<WebResponse> {
    request_on_stream(DataStream::open(connection).await?, request, false).await
}

pub async fn request_on_stream(
    stream: DataStream,
    request: WebRequest,
    receipt: bool,
) -> io::Result<WebResponse> {
    let (head, mut body) = begin_response(stream, request, receipt).await?;
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next().await? {
        bytes.extend(chunk);
    }
    Ok(WebResponse {
        url: head.url,
        status: head.status,
        headers: head.headers,
        body: bytes,
    })
}

pub struct ResponseBody {
    stream: DataStream,
    received: usize,
    receipt: bool,
    finished: bool,
}

impl ResponseBody {
    pub async fn next(&mut self) -> io::Result<Option<Vec<u8>>> {
        if self.finished {
            return Ok(None);
        }
        let chunk = self.stream.read_chunk().await?;
        if chunk.is_empty() {
            if self.receipt {
                self.stream.write_chunk(&[]).await?;
                self.stream.finish()?;
            }
            self.finished = true;
            return Ok(None);
        }
        self.received += chunk.len();
        if self.received > MAX_BODY {
            return Err(invalid("Web body too large"));
        }
        Ok(Some(chunk))
    }
}

pub async fn begin_response(
    mut stream: DataStream,
    request: WebRequest,
    receipt: bool,
) -> io::Result<(ResponseHead, ResponseBody)> {
    write_head(
        &mut stream,
        &RequestHead {
            url: request.url,
            method: request.method,
            headers: request.headers,
            socket: false,
        },
    )
    .await?;
    write_body(&mut stream, &request.body, MAX_REQUEST_BODY).await?;
    if !receipt {
        stream.finish()?;
    }
    let head: ResponseHead = read_head(&mut stream).await?;
    Ok((
        head,
        ResponseBody {
            stream,
            received: 0,
            receipt,
            finished: false,
        },
    ))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum WebSocketMessage {
    Text {
        text: String,
    },
    Binary {
        #[serde(with = "body_base64")]
        data: Vec<u8>,
    },
    Close {
        code: u16,
        reason: String,
    },
}
impl WebSocketMessage {
    pub fn validate(&self) -> io::Result<()> {
        let length = match self {
            Self::Text { text } => text.len(),
            Self::Binary { data } => data.len(),
            Self::Close { code, reason } => {
                if !matches!(code, 1000..=1015 | 3000..=4999) || reason.len() > 123 {
                    return Err(invalid("invalid WebSocket close"));
                }
                2 + reason.len()
            }
        };
        if length > MAX_SOCKET_MESSAGE {
            return Err(invalid("WebSocket message too large"));
        }
        Ok(())
    }
    pub fn is_close(&self) -> bool {
        matches!(self, Self::Close { .. })
    }
}
pub async fn write_socket_message(
    writer: &mut crate::data_stream::DataWriter,
    message: &WebSocketMessage,
) -> io::Result<()> {
    message.validate()?;
    let mut record = Vec::new();
    match message {
        WebSocketMessage::Text { text } => {
            record.push(1);
            record.extend_from_slice(text.as_bytes());
        }
        WebSocketMessage::Binary { data } => {
            record.push(2);
            record.extend_from_slice(data);
        }
        WebSocketMessage::Close { code, reason } => {
            record.push(8);
            record.extend_from_slice(&code.to_be_bytes());
            record.extend_from_slice(reason.as_bytes());
        }
    }
    writer.write_chunk(&record).await
}
pub async fn read_socket_message(
    reader: &mut crate::data_stream::DataReader,
) -> io::Result<WebSocketMessage> {
    decode_socket_message(&reader.read_chunk().await?)
}

pub fn decode_socket_message(record: &[u8]) -> io::Result<WebSocketMessage> {
    if record.len() > MAX_SOCKET_MESSAGE + 1 {
        return Err(invalid("WebSocket message too large"));
    }
    let message = match record.split_first() {
        Some((1, data)) => WebSocketMessage::Text {
            text: String::from_utf8(data.to_vec())
                .map_err(|_| invalid("invalid WebSocket text"))?,
        },
        Some((2, data)) => WebSocketMessage::Binary {
            data: data.to_vec(),
        },
        Some((8, data)) if data.len() >= 2 => WebSocketMessage::Close {
            code: u16::from_be_bytes([data[0], data[1]]),
            reason: String::from_utf8(data[2..].to_vec())
                .map_err(|_| invalid("invalid WebSocket close reason"))?,
        },
        _ => return Err(invalid("invalid WebSocket message")),
    };
    message.validate()?;
    Ok(message)
}

const SOCKET_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// Run both directions until the remote close has been delivered and, on a
/// member stream, acknowledged. The host races this entire future against
/// cancellation and disconnect, then publishes its outcome before dropping
/// the incoming sender (which makes the terminal read observable).
pub async fn consume_socket(
    writer: &mut crate::data_stream::DataWriter,
    reader: &mut crate::data_stream::DataReader,
    mut outgoing: mpsc::Receiver<WebSocketMessage>,
    incoming: &mpsc::Sender<WebSocketMessage>,
    receipt: bool,
) -> io::Result<()> {
    use n0_future::time::timeout;

    let stop = CancellationToken::new();
    let stopped = stop.cancelled();
    let sending = async move {
        tokio::pin!(stopped);
        loop {
            let message = tokio::select! {
                biased;
                _ = &mut stopped => break,
                message = outgoing.recv() => message.ok_or(io::ErrorKind::BrokenPipe)?,
            };
            write_socket_message(writer, &message).await?;
            if message.is_close() {
                break;
            }
        }
        Ok::<_, io::Error>(writer)
    };
    let receiving = async {
        loop {
            let message = read_socket_message(reader).await?;
            let closed = message.is_close();
            incoming
                .send(message)
                .await
                .map_err(|_| io::ErrorKind::BrokenPipe)?;
            if closed {
                return Ok::<_, io::Error>(());
            }
        }
    };
    tokio::pin!(sending, receiving);
    let sent = tokio::select! {
        biased;
        result = &mut receiving => {
            result?;
            stop.cancel();
            None
        }
        result = &mut sending => {
            let writer = result?;
            timeout(SOCKET_CLOSE_TIMEOUT, receiving)
                .await
                .map_err(|_| io::ErrorKind::TimedOut)??;
            Some(writer)
        }
    };
    if receipt {
        timeout(SOCKET_CLOSE_TIMEOUT, async {
            // A cancelled partial write poisons the writer. Finish just that
            // record within the receipt budget, never dequeue another one.
            let writer = match sent {
                Some(writer) => writer,
                None => sending.await?,
            };
            writer.write_chunk(&[]).await?;
            writer.finish()
        })
        .await
        .map_err(|_| io::ErrorKind::TimedOut)??;
    }
    Ok(())
}

/// Enqueue and handshake share a deadline. The host supplies the exact owner
/// to join. Retire the public handle synchronously on the first poll; the
/// caller's private slot still holds the real handshake outcome.
pub async fn close_socket(
    cancel: &CancellationToken,
    outgoing: &mpsc::Sender<WebSocketMessage>,
    joined: impl Future<Output = ()>,
    retire: impl FnOnce(),
) -> Result<(), &'static str> {
    use n0_future::time::timeout;

    let _close_owner = cancel.clone().drop_guard();
    retire();
    tokio::pin!(joined);
    let protocol = async {
        if !cancel.is_cancelled() {
            // A remote-first close can already have stopped the sender.
            // Only the owner's terminal outcome determines success.
            let _ = outgoing
                .send(WebSocketMessage::Close {
                    code: 1000,
                    reason: String::new(),
                })
                .await;
        }
        joined.as_mut().await;
    };
    if timeout(SOCKET_CLOSE_TIMEOUT, protocol).await.is_ok() {
        return Ok(());
    }
    cancel.cancel();
    timeout(Duration::from_secs(1), joined)
        .await
        .map_err(|_| "WebSocket cancelled owner did not finish")?;
    Err("WebSocket close handshake did not finish")
}

pub(crate) async fn open_socket(
    connection: &iroh::endpoint::Connection,
    url: String,
    headers: Vec<(String, String)>,
) -> io::Result<(DataStream, ResponseHead)> {
    open_socket_on_stream(DataStream::open(connection).await?, url, headers).await
}

pub async fn open_socket_on_stream(
    mut stream: DataStream,
    url: String,
    headers: Vec<(String, String)>,
) -> io::Result<(DataStream, ResponseHead)> {
    write_head(
        &mut stream,
        &RequestHead {
            url,
            method: "GET".into(),
            headers,
            socket: true,
        },
    )
    .await?;
    write_body(&mut stream, &[], MAX_REQUEST_BODY).await?;
    let ready: ResponseHead = read_head(&mut stream).await?;
    if ready.status != 101 {
        return Err(invalid("WebSocket target did not upgrade"));
    }
    Ok((stream, ready))
}
pub(crate) fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

mod body_base64 {
    use super::*;
    pub fn serialize<S: serde::Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<u8>, D::Error> {
        let value = String::deserialize(deserializer)?;
        if value.len() > MAX_BODY.div_ceil(3) * 4 {
            return Err(serde::de::Error::custom("Web body too large"));
        }
        STANDARD.decode(value).map_err(serde::de::Error::custom)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod socket_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn preview_recognizes_redirects_without_treating_location_as_navigation() {
        let mut head = ResponseHead {
            url: "http://intranet/docs".into(),
            status: 302,
            headers: vec![("LoCaTiOn".into(), " /docs/\t".into())],
        };
        for status in [301, 302, 303, 307, 308] {
            head.status = status;
            assert_eq!(
                head.preview_disposition().unwrap(),
                PreviewDisposition::Redirect { location: "/docs/" }
            );
        }
        for status in [200, 304, 404] {
            head.status = status;
            assert_eq!(
                head.preview_disposition().unwrap(),
                PreviewDisposition::Body
            );
        }
        head.status = 302;
        head.headers.push(("location".into(), "/another/".into()));
        assert!(head.preview_disposition().is_err());
        head.headers.pop();
        head.headers[0].1 = "/docs/\r\n".into();
        assert!(head.preview_disposition().is_err());
        head.headers.clear();
        assert!(head.preview_disposition().is_err());
    }

    #[tokio::test]
    async fn binary_preview_moves_the_queued_chunk_without_json() {
        let (slot, sender) = ResponseSlot::new(CancellationToken::new());
        assert!(slot.read_event().await.unwrap().is_none());
        let body = vec![0, 0xff, 0x80];
        let ptr = body.as_ptr();
        assert!(sender.try_send(ResponseEvent::Chunk { body }).is_ok());
        let Some(ResponseEvent::Chunk { body }) = slot.read_event().await.unwrap() else {
            panic!("expected raw chunk")
        };
        assert_eq!(body.as_ptr(), ptr);
        drop(sender);
        slot.finish();
        assert!(matches!(
            slot.read_event().await.unwrap(),
            Some(ResponseEvent::Failed)
        ));
    }

    // Length-prefixed close, code 1000, no reason.
    const CLOSE: &[u8] = &[0, 0, 0, 3, 8, 3, 232];

    #[tokio::test]
    async fn remote_close_stops_queued_sends_and_only_members_acknowledge() {
        for member in [false, true] {
            let (stream, mut wire, mut peer) = DataStream::local(64);
            let (mut writer, mut reader) = stream.split();
            let (send, outgoing) = mpsc::channel(1);
            let (incoming, mut read) = mpsc::channel(1);
            send.try_send(WebSocketMessage::Text {
                text: "late".into(),
            })
            .unwrap();
            peer.write_all(CLOSE).await.unwrap();
            consume_socket(&mut writer, &mut reader, outgoing, &incoming, member)
                .await
                .unwrap();
            assert!(read.try_recv().unwrap().is_close());
            if member {
                assert_eq!(
                    writer.write_chunk(&[]).await.unwrap_err().kind(),
                    io::ErrorKind::BrokenPipe
                );
            }
            drop(writer);
            let mut records = Vec::new();
            wire.read_to_end(&mut records).await.unwrap();
            assert_eq!(records, if member { vec![0; 4] } else { vec![] });
        }
    }

    #[tokio::test]
    async fn abandoned_close_retires_only_the_explicit_handle() {
        let cancel = CancellationToken::new();
        let (send, _recv) = mpsc::channel(1);
        let mut handles = vec![1, 2];
        let mut close = Box::pin(close_socket(&cancel, &send, std::future::pending(), || {
            handles.retain(|id| *id != 1);
        }));
        assert!(futures_util::poll!(close.as_mut()).is_pending());
        drop(close);
        assert!(cancel.is_cancelled());
        assert_eq!(handles, [2]);
    }

    #[tokio::test]
    async fn local_close_drains_the_partial_read_before_acknowledging() {
        let (stream, mut wire, mut peer) = DataStream::local(64);
        let (mut writer, mut reader) = stream.split();
        let (send, outgoing) = mpsc::channel(1);
        let (incoming, mut read) = mpsc::channel(2);
        let cancel = CancellationToken::new();
        peer.write_all(&[0, 0]).await.unwrap();
        let consumer = consume_socket(&mut writer, &mut reader, outgoing, &incoming, true);
        let close = close_socket(
            &cancel,
            &send,
            async {
                consumer.await.unwrap();
            },
            || {},
        );
        let target = async {
            let mut local = [0; 7];
            wire.read_exact(&mut local).await.unwrap();
            assert_eq!(&local[..], CLOSE);
            peer.write_all(&[0, 2, 1, b'x']).await.unwrap();
            peer.write_all(CLOSE).await.unwrap();
            assert_eq!(wire.read_u32().await.unwrap(), 0);
            assert_eq!(wire.read(&mut [0]).await.unwrap(), 0);
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(close, target)
        })
        .await
        .unwrap();
        result.unwrap();
        assert!(matches!(read.try_recv(), Ok(WebSocketMessage::Text { text }) if text == "x"));
        assert!(read.try_recv().unwrap().is_close());
    }

    #[tokio::test]
    async fn sending_close_alone_never_completes_the_handshake() {
        let (stream, mut wire, _peer) = DataStream::local(64);
        let (mut writer, mut reader) = stream.split();
        let (send, outgoing) = mpsc::channel(1);
        let (incoming, mut read) = mpsc::channel(1);
        send.try_send(WebSocketMessage::Close {
            code: 1000,
            reason: String::new(),
        })
        .unwrap();
        let result = tokio::time::timeout(
            Duration::from_millis(6250),
            consume_socket(&mut writer, &mut reader, outgoing, &incoming, true),
        )
        .await
        .expect("receive drain did not time out");
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(read.try_recv().is_err());
        drop(writer);
        let mut records = Vec::new();
        wire.read_to_end(&mut records).await.unwrap();
        assert_eq!(records, CLOSE);
    }

    #[tokio::test]
    async fn remote_close_finishes_the_in_flight_record_before_the_receipt() {
        let (stream, mut wire, mut peer) = DataStream::local(8);
        let (mut writer, mut reader) = stream.split();
        let (send, outgoing) = mpsc::channel(1);
        let (incoming, mut read) = mpsc::channel(1);
        send.try_send(WebSocketMessage::Binary { data: vec![7; 32] })
            .unwrap();
        let consumer = consume_socket(&mut writer, &mut reader, outgoing, &incoming, true);
        let target = async {
            assert_eq!(wire.read_u32().await.unwrap(), 33);
            assert_eq!(wire.read_u8().await.unwrap(), 2);
            peer.write_all(CLOSE).await.unwrap();
            assert!(read.recv().await.unwrap().is_close());
            let mut bytes = [0; 32];
            wire.read_exact(&mut bytes).await.unwrap();
            assert_eq!(bytes, [7; 32]);
            assert_eq!(wire.read_u32().await.unwrap(), 0);
            assert_eq!(wire.read(&mut [0]).await.unwrap(), 0);
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(consumer, target)
        })
        .await
        .unwrap();
        result.unwrap();
    }

    #[tokio::test]
    async fn a_blocked_member_receipt_fails_without_an_explicit_close() {
        let (stream, mut wire, mut peer) = DataStream::local(1);
        let (mut writer, mut reader) = stream.split();
        let (_send, outgoing) = mpsc::channel(1);
        let (incoming, mut read) = mpsc::channel(1);
        let consumer = consume_socket(&mut writer, &mut reader, outgoing, &incoming, true);
        let started = std::time::Instant::now();
        let (result, sent) = tokio::time::timeout(Duration::from_millis(6250), async {
            tokio::join!(consumer, peer.write_all(CLOSE))
        })
        .await
        .expect("receipt did not time out");
        sent.unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() >= SOCKET_CLOSE_TIMEOUT);
        assert!(read.try_recv().unwrap().is_close());
        // Exactly one byte of the empty record fit before the timeout.
        assert_eq!(wire.read_u8().await.unwrap(), 0);
        assert_eq!(wire.read(&mut [0]).await.unwrap(), 0);
    }
}

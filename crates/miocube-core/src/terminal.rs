//! Terminal workspaces and bounded attachment records shared by Native/WASM.
use crate::{
    business_channel::{
        BusinessChannel, ChannelFailure, ChannelTransport, OpenReceiptLost, RecoveryExpired,
        first_open_failure,
    },
    channel_stream::ChannelStream,
    data_stream::DataStream,
    forwarding::ChannelRequest,
    service_policy::{Service, ServiceAccess},
};
use n0_future::time::Instant;
use p2panda_core::VerifyingKey;
use serde::{Deserialize, Serialize};
use std::io;
use tokio::sync::mpsc;

pub const TERMINAL_ALPN: &[u8] = b"miocube/terminal/1";
pub const MAX_BYTES: usize = 16 * 1024;
pub const QUEUE_CAPACITY: usize = 16;
pub const MAX_WORKSPACES: usize = 16;
pub const MAX_WORKSPACE_NAME_LEN: usize = 64;

/// Local provider configuration.
///
/// An empty `directory` (the production default) attaches directly to the user's
/// default `tmux` server (or inside the selected WSL distribution on Windows).
/// A non-empty absolute path selects an isolated tmux socket directory for tests.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalProvider {
    #[serde(default)]
    pub directory: String,
    #[serde(default)]
    pub distribution: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum TerminalRequest {
    Create {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
    },
    List,
    End {
        workspace: String,
    },
    AttachChannel {
        workspace: String,
        columns: u16,
        rows: u16,
        channel: ChannelRequest,
    },
    Attach {
        workspace: String,
        columns: u16,
        rows: u16,
    },
}
impl TerminalRequest {
    pub fn validate(&self) -> io::Result<()> {
        match self {
            Self::Create {
                workspace: Some(workspace),
            }
            | Self::End { workspace } => validate_workspace(workspace),
            Self::AttachChannel {
                workspace,
                columns,
                rows,
                ..
            }
            | Self::Attach {
                workspace,
                columns,
                rows,
            } => {
                validate_workspace(workspace)?;
                validate_size(*columns, *rows)
            }
            Self::Create { workspace: None } | Self::List => Ok(()),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum TerminalInput {
    Bytes { data: Vec<u8> },
    Resize { columns: u16, rows: u16 },
    Detach,
}
impl TerminalInput {
    /// Local line mode adds exactly one carriage return. Callers must still
    /// await acceptance by the current attachment before clearing the draft.
    pub fn line(text: &str) -> io::Result<Self> {
        if text.len() >= MAX_BYTES {
            return Err(invalid("terminal input too large"));
        }
        let mut data = Vec::with_capacity(text.len() + 1);
        data.extend_from_slice(text.as_bytes());
        data.push(b'\r');
        Ok(Self::Bytes { data })
    }

    pub fn validate(&self) -> io::Result<()> {
        match self {
            Self::Bytes { data } if data.len() > MAX_BYTES => {
                Err(invalid("terminal input too large"))
            }
            Self::Resize { columns, rows } => validate_size(*columns, *rows),
            _ => Ok(()),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum TerminalOutput {
    Bytes { data: Vec<u8> },
    Detached,
}
impl TerminalOutput {
    pub fn validate(&self) -> io::Result<()> {
        if matches!(self, Self::Bytes { data } if data.len() > MAX_BYTES) {
            return Err(invalid("terminal output too large"));
        }
        Ok(())
    }
    pub fn detached(&self) -> bool {
        matches!(self, Self::Detached)
    }
}

/// The open receipt identifies the actual retained workspace, never the
/// short-lived attachment ID. A one-shot command keeps its cleanup guard.
pub fn retained_workspace(
    attached: &serde_json::Value,
    one_shot: bool,
) -> io::Result<Option<String>> {
    if one_shot {
        return Ok(None);
    }
    let workspace = attached["workspace"]
        .as_str()
        .filter(|_| attached["attached"] == true)
        .ok_or_else(|| invalid("missing terminal workspace"))?;
    validate_workspace(workspace)?;
    Ok(Some(workspace.to_owned()))
}

/// A bounded display projection for one attachment. Keep incomplete UTF-8
/// between records and only cut at scalar boundaries inside the UTF-16 budget.
#[derive(Default)]
pub struct TerminalTail {
    text: String,
    partial: Vec<u8>,
}

impl TerminalTail {
    pub fn push(&mut self, bytes: &[u8]) -> &str {
        self.partial.extend_from_slice(bytes);
        let mut rest = self.partial.as_slice();
        loop {
            match std::str::from_utf8(rest) {
                Ok(text) => {
                    self.text.push_str(text);
                    rest = &[];
                    break;
                }
                Err(error) => {
                    let (valid, suffix) = rest.split_at(error.valid_up_to());
                    self.text.push_str(std::str::from_utf8(valid).unwrap());
                    let Some(len) = error.error_len() else {
                        rest = suffix;
                        break;
                    };
                    self.text.push(char::REPLACEMENT_CHARACTER);
                    rest = &suffix[len..];
                }
            }
        }
        let consumed = self.partial.len() - rest.len();
        self.partial.drain(..consumed);
        self.trim()
    }

    pub fn finish(&mut self) -> &str {
        if !self.partial.is_empty() {
            self.text.push(char::REPLACEMENT_CHARACTER);
            self.partial.clear();
        }
        self.trim()
    }

    fn trim(&mut self) -> &str {
        let mut units = 0;
        for (index, ch) in self.text.char_indices().rev() {
            units += ch.len_utf16();
            if units > 4096 {
                self.text.drain(..index + ch.len_utf8());
                break;
            }
        }
        &self.text
    }
}

pub fn validate_workspace(value: &str) -> io::Result<()> {
    let bytes = value.as_bytes();
    if bytes.is_empty()
        || bytes.len() > MAX_WORKSPACE_NAME_LEN
        || !bytes[0].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(invalid("invalid terminal workspace"));
    }
    Ok(())
}
pub fn validate_size(columns: u16, rows: u16) -> io::Result<()> {
    if !(2..=512).contains(&columns) || !(2..=512).contains(&rows) {
        return Err(invalid("terminal size outside 2..512"));
    }
    Ok(())
}
pub fn peer_permitted(access: &ServiceAccess, peer: VerifyingKey) -> bool {
    access.can_contact_service(Service::Terminal, peer)
}
pub(crate) fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

pub async fn open_on_stream(
    mut stream: DataStream,
    request: &TerminalRequest,
) -> io::Result<(DataStream, serde_json::Value)> {
    request.validate()?;
    stream.write_control(request).await?;
    let reply: serde_json::Value = stream.read_control().await?;
    if reply["ok"] != true {
        return Err(invalid("terminal operation rejected"));
    }
    Ok((stream, reply))
}

pub(crate) async fn write_input(
    writer: &mut crate::data_stream::DataWriter,
    message: &TerminalInput,
) -> io::Result<()> {
    message.validate()?;
    match message {
        TerminalInput::Bytes { data } => writer.write_tagged(1, data).await,
        TerminalInput::Resize { columns, rows } => {
            let [a, b] = columns.to_be_bytes();
            let [c, d] = rows.to_be_bytes();
            writer.write_tagged(2, &[a, b, c, d]).await
        }
        TerminalInput::Detach => writer.write_chunk(&[3]).await,
    }
}
pub async fn read_input(reader: &mut crate::data_stream::DataReader) -> io::Result<TerminalInput> {
    let mut bytes = reader.read_chunk().await?;
    if bytes.first() == Some(&1) && bytes.len() <= MAX_BYTES + 1 {
        bytes.remove(0);
        return Ok(TerminalInput::Bytes { data: bytes });
    }
    input_record(&bytes)
}
pub fn input_record(bytes: &[u8]) -> io::Result<TerminalInput> {
    let message = match bytes.split_first() {
        Some((1, data)) if data.len() <= MAX_BYTES => TerminalInput::Bytes {
            data: data.to_vec(),
        },
        Some((2, [a, b, c, d])) => TerminalInput::Resize {
            columns: u16::from_be_bytes([*a, *b]),
            rows: u16::from_be_bytes([*c, *d]),
        },
        Some((3, [])) => TerminalInput::Detach,
        _ => return Err(invalid("invalid terminal input")),
    };
    message.validate()?;
    Ok(message)
}
pub async fn write_output(
    writer: &mut crate::data_stream::DataWriter,
    message: &TerminalOutput,
) -> io::Result<()> {
    message.validate()?;
    match message {
        TerminalOutput::Bytes { data } => writer.write_tagged(1, data).await,
        TerminalOutput::Detached => writer.write_chunk(&[3]).await,
    }
}
pub async fn read_output(
    reader: &mut crate::data_stream::DataReader,
) -> io::Result<TerminalOutput> {
    let mut bytes = reader.read_chunk().await?;
    match bytes.as_slice() {
        [1, ..] if bytes.len() <= MAX_BYTES + 1 => {
            bytes.remove(0);
            Ok(TerminalOutput::Bytes { data: bytes })
        }
        [3] => Ok(TerminalOutput::Detached),
        _ => Err(invalid("invalid terminal output")),
    }
}

/// A replacement changes the paired streams, never the workspace or terminal size.
pub struct AttachmentTarget {
    workspace: String,
    columns: u16,
    rows: u16,
}

pub type AttachmentCarrier<T> = (T, ChannelStream, ChannelRequest);

impl AttachmentTarget {
    pub fn new(workspace: String, columns: u16, rows: u16) -> io::Result<Self> {
        validate_workspace(&workspace)?;
        validate_size(columns, rows)?;
        Ok(Self {
            workspace,
            columns,
            rows,
        })
    }

    fn request(&self, channel: ChannelRequest) -> TerminalRequest {
        TerminalRequest::AttachChannel {
            workspace: self.workspace.clone(),
            columns: self.columns,
            rows: self.rows,
            channel,
        }
    }

    /// Do not publish a handle until this attachment's Ready is confirmed.
    pub async fn open<T, F>(
        &self,
        business: &BusinessChannel,
        carrier: AttachmentCarrier<T>,
        mut reconnect: impl FnMut(Instant, ChannelRequest) -> F,
    ) -> Result<AttachmentCarrier<T>, ChannelFailure>
    where
        F: Future<Output = Result<AttachmentCarrier<T>, ChannelFailure>>,
    {
        self.confirm(
            business,
            carrier,
            None,
            &mut reconnect,
            attachment_handshake,
        )
        .await
        .map_err(first_open_failure)
    }

    async fn confirm<T, S, F, H>(
        &self,
        business: &BusinessChannel,
        (mut transport, mut stream, mut sent): (T, S, ChannelRequest),
        mut deadline: Option<Instant>,
        reconnect: &mut impl FnMut(Instant, ChannelRequest) -> F,
        handshake: impl Fn(S, TerminalRequest, Option<Instant>) -> H,
    ) -> Result<(T, S, ChannelRequest), ChannelFailure>
    where
        F: Future<Output = Result<(T, S, ChannelRequest), ChannelFailure>>,
        H: Future<Output = Result<S, ChannelFailure>>,
    {
        loop {
            match handshake(stream, self.request(sent.clone()), deadline).await {
                Ok(ready) => return Ok((transport, ready, sent)),
                Err(error) if error.is::<OpenReceiptLost>() => {
                    let at = *deadline.get_or_insert_with(|| business.begin_recovery());
                    let left = crate::connection_budget::remaining_at(at, Instant::now())
                        .ok_or(RecoveryExpired)?;
                    (transport, stream, sent) = n0_future::time::timeout(left, reconnect(at, sent))
                        .await
                        .map_err(|_| RecoveryExpired)??;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Keep terminal I/O on the established business channel across carrier cuts.
    pub async fn carry<T: ChannelTransport, F>(
        &self,
        business: &BusinessChannel,
        (mut transport, mut stream, mut sent): AttachmentCarrier<T>,
        mut reconnect: impl FnMut(Instant, ChannelRequest) -> F,
    ) -> Result<(), ChannelFailure>
    where
        F: Future<Output = Result<AttachmentCarrier<T>, ChannelFailure>>,
    {
        loop {
            let reconnect = &mut reconnect;
            let sent = &mut sent;
            let next = business
                .carry_or_reopen(stream, &transport, |at| async move {
                    let carrier = reconnect(at, sent.clone()).await?;
                    let (next, stream, request) = self
                        .confirm(business, carrier, Some(at), reconnect, attachment_handshake)
                        .await?;
                    *sent = request;
                    Ok((next, stream, ()))
                })
                .await?;
            match next {
                Some(next) => (transport, stream) = next,
                None => return Ok(()),
            }
        }
    }
}

async fn attachment_handshake(
    stream: ChannelStream,
    request: TerminalRequest,
    deadline: Option<Instant>,
) -> Result<ChannelStream, ChannelFailure> {
    stream.open_terminal(&request, deadline).await
}

/// If terminal I/O finishes normally, wait for the detach receipt to be carried.
/// If the carrier finishes first, let the terminal reader drain its accepted output.
pub async fn finish_attachment(
    io: impl Future<Output = bool>,
    carried: impl Future<Output = Result<(), ChannelFailure>>,
) -> bool {
    use futures_util::future::{Either, select};

    match select(std::pin::pin!(io), std::pin::pin!(carried)).await {
        Either::Left((completed, carried)) => completed && carried.await.is_ok(),
        Either::Right((_, io)) => io.await,
    }
}

/// Detach one attachment, leaving its workspace available for reattachment.
/// The host sends Detach under its usual input rules and observes its owner's
/// exit; neither future needs to hold the attachment registry across an await.
pub async fn detach_attachment<E>(
    cancel: &tokio_util::sync::CancellationToken,
    incoming: &tokio::sync::Mutex<tokio::sync::mpsc::Receiver<TerminalOutput>>,
    send_detach: impl Future<Output = Result<(), E>>,
    joined: impl Future<Output = ()>,
) -> Result<(), &'static str> {
    use n0_future::time::{Duration, timeout};

    let _close = cancel.clone().drop_guard();
    tokio::pin!(joined);
    let protocol = async {
        if !cancel.is_cancelled() {
            // The owner may already be closing. Its outcome is authoritative.
            let _ = send_detach.await;
        }
        let mut output = incoming.lock().await;
        tokio::select! {
            biased;
            _ = &mut joined => {}
            _ = async { while output.recv().await.is_some() {} } => joined.as_mut().await,
        }
    };
    if timeout(Duration::from_secs(5), protocol).await.is_ok() {
        return Ok(());
    }

    cancel.cancel();
    timeout(Duration::from_secs(1), joined)
        .await
        .map_err(|_| "terminal cancelled owner did not settle")?;
    Err("terminal detach exceeded deadline; workspace retained")
}

/// Only the terminal reader owns the final permit. No amount of output
/// pressure can spend it, and FIFO preserves bytes-before-Detached ordering.
pub struct OutputSender {
    body: mpsc::Sender<TerminalOutput>,
    end: mpsc::OwnedPermit<TerminalOutput>,
}

pub fn output_queue() -> (OutputSender, mpsc::Receiver<TerminalOutput>) {
    let (body, receiver) = mpsc::channel(QUEUE_CAPACITY + 1);
    let end = body.clone().try_reserve_owned().expect("new output queue");
    (OutputSender { body, end }, receiver)
}

/// Native and WASM share this bounded loop. Opposite-direction traffic cannot discard a partial record.
pub async fn consume_on_stream(
    stream: DataStream,
    peer_closed: impl std::future::Future<Output = ()>,
    cancel: &tokio_util::sync::CancellationToken,
    mut outgoing: tokio::sync::mpsc::Receiver<TerminalInput>,
    incoming: OutputSender,
    send_receipt: bool,
) -> bool {
    use futures_util::FutureExt;
    use std::time::Duration;
    let (mut writer, mut reader) = stream.split();
    let completed = {
        let finish_sending = tokio_util::sync::CancellationToken::new();
        let sending = async {
            loop {
                let message = tokio::select! { biased;
                    _ = finish_sending.cancelled() => return Ok::<_, io::Error>(()),
                    message = outgoing.recv() => message.ok_or_else(|| invalid("terminal owner ended"))?,
                };
                // Normal completion stops between records. Cancelling this write
                // and then writing the receipt would splice it into the payload.
                write_input(&mut writer, &message).await?;
                if matches!(message, TerminalInput::Detach) {
                    return Ok::<_, io::Error>(());
                }
            }
        }
        .fuse();
        let receiving = async {
            loop {
                let message = read_output(&mut reader).await?;
                if message.detached() {
                    if incoming.body.is_closed() {
                        return Err(invalid("terminal output reader ended"));
                    }
                    incoming.end.send(message);
                    return Ok::<_, io::Error>(());
                }
                incoming
                    .body
                    .send(message)
                    .await
                    .map_err(|_| invalid("terminal output reader ended"))?;
            }
        }
        .fuse();
        let stopped = cancel.cancelled().fuse();
        let closed = peer_closed.fuse();
        futures_util::pin_mut!(sending, receiving, stopped, closed);
        futures_util::select_biased! {
            _ = stopped => false,
            result = receiving => {
                if result.is_err() { false } else {
                    finish_sending.cancel();
                    let drain = n0_future::time::timeout(Duration::from_secs(5), sending).fuse();
                    futures_util::pin_mut!(drain);
                    futures_util::select_biased! {
                        _ = stopped => false,
                        result = drain => result.is_ok_and(|result| result.is_ok()),
                        _ = closed => false,
                    }
                }
            },
            _ = closed => false,
            result = sending => {
                if result.is_err() { false } else {
                    let drain = n0_future::time::timeout(Duration::from_secs(5), receiving).fuse();
                    futures_util::pin_mut!(drain);
                    futures_util::select_biased! {
                        _ = stopped => false,
                        result = drain => result.is_ok_and(|result| result.is_ok()),
                        _ = closed => false,
                    }
                }
            }
        }
    };
    if completed && send_receipt {
        return n0_future::time::timeout(Duration::from_secs(5), async {
            writer.write_chunk(&[]).await?;
            writer.finish()
        })
        .await
        .is_ok_and(|result| result.is_ok());
    }
    completed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::{pending, ready};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::{Mutex, mpsc, oneshot};
    use tokio_util::sync::CancellationToken;

    #[test]
    fn workspace_validation_accepts_tmux_names_and_rejects_delimiters_and_flags() {
        for valid in [
            "0",
            "1",
            "main",
            "api-prod",
            "dev_1",
            &format!("mio-{}", "a".repeat(32)),
            &"x".repeat(MAX_WORKSPACE_NAME_LEN),
        ] {
            assert!(
                validate_workspace(valid).is_ok(),
                "expected valid workspace: {valid:?}"
            );
        }
        for invalid in [
            "",
            "-flag",
            "_leading",
            "a.b",
            "a:b",
            "a b",
            "../escape",
            "a/b",
            "a\nb",
            &"x".repeat(MAX_WORKSPACE_NAME_LEN + 1),
        ] {
            assert!(
                validate_workspace(invalid).is_err(),
                "expected invalid workspace: {invalid:?}"
            );
        }
        assert!(
            TerminalRequest::Create {
                workspace: Some("api-prod".into())
            }
            .validate()
            .is_ok()
        );
        assert!(
            TerminalRequest::Create {
                workspace: Some("bad:name".into())
            }
            .validate()
            .is_err()
        );
        assert!(TerminalRequest::Create { workspace: None }.validate().is_ok());
    }

    #[test]
    fn retained_workspace_comes_from_the_attachment_only_in_interactive_mode() {
        let name = format!("mio-{}", "a".repeat(32));
        let opened = serde_json::json!({"attached":true, "workspace":name, "id":"7"});
        assert_eq!(retained_workspace(&opened, false).unwrap(), Some(name));
        assert_eq!(retained_workspace(&opened, true).unwrap(), None);
        assert!(retained_workspace(&serde_json::json!({"id":"7"}), false).is_err());
    }

    #[test]
    fn terminal_line_includes_cr_in_the_utf8_limit() {
        for line in [
            "a".repeat(MAX_BYTES - 1),
            format!("{}abc", "😀".repeat(4095)),
        ] {
            let TerminalInput::Bytes { data } = TerminalInput::line(&line).unwrap() else {
                panic!("expected input bytes");
            };
            assert_eq!(data.len(), MAX_BYTES);
            assert_eq!(data.last(), Some(&b'\r'));
            assert!(TerminalInput::line(&(line + "a")).is_err());
        }
    }

    #[test]
    fn display_tail_never_splits_a_surrogate_pair_or_a_utf8_record() {
        for count in [4094, 4095, 4096] {
            let mut tail = TerminalTail::default();
            let symbol = "😀".as_bytes();
            assert_eq!(tail.push(&symbol[..2]), "");
            assert_eq!(tail.push(&symbol[2..]), "😀");
            let suffix = "a".repeat(count);
            let expected = if count == 4094 {
                format!("😀{suffix}")
            } else {
                suffix.clone()
            };
            assert_eq!(tail.push(suffix.as_bytes()), expected);
            assert_eq!(tail.finish(), expected);
        }
    }

    #[tokio::test]
    async fn full_body_queue_does_not_delay_natural_detach_receipt() {
        for count in [QUEUE_CAPACITY - 1, QUEUE_CAPACITY, QUEUE_CAPACITY + 1] {
            let (stream, mut outbound, mut inbound) = DataStream::local(256);
            let (_send, outgoing) = mpsc::channel(1);
            let (incoming, mut output) = output_queue();
            let cancel = CancellationToken::new();
            for index in 0..count {
                inbound.write_u32(2).await.unwrap();
                inbound.write_all(&[1, index as u8]).await.unwrap();
            }
            inbound.write_u32(1).await.unwrap();
            inbound.write_u8(3).await.unwrap();
            let mut consumer = std::pin::pin!(consume_on_stream(
                stream,
                pending(),
                &cancel,
                outgoing,
                incoming,
                true,
            ));
            let mut first = 0;
            if count > QUEUE_CAPACITY {
                assert!(futures_util::poll!(&mut consumer).is_pending());
                assert!(
                    matches!(output.recv().await, Some(TerminalOutput::Bytes { data }) if data == [0])
                );
                first = 1;
            }
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(1), consumer)
                    .await
                    .unwrap()
            );
            assert_eq!(outbound.read_u32().await.unwrap(), 0);
            for index in first..count {
                assert!(
                    matches!(output.recv().await, Some(TerminalOutput::Bytes { data }) if data == [index as u8])
                );
            }
            assert!(output.recv().await.unwrap().detached());
            assert!(output.recv().await.is_none());
        }
    }

    #[tokio::test]
    async fn tagged_binary_roundtrip_keeps_one_frame() {
        let (stream, mut rx, mut tx) = DataStream::local(MAX_BYTES + 5);
        let (mut writer, mut reader) = stream.split();
        let data = vec![0xff; MAX_BYTES];
        write_output(&mut writer, &TerminalOutput::Bytes { data: data.clone() })
            .await
            .unwrap();
        let mut frame = vec![0; MAX_BYTES + 5];
        rx.read_exact(&mut frame).await.unwrap();
        assert_eq!(&frame[..4], &((MAX_BYTES + 1) as u32).to_be_bytes());
        assert_eq!(frame[4], 1);
        tx.write_all(&frame).await.unwrap();
        assert!(
            matches!(read_output(&mut reader).await.unwrap(), TerminalOutput::Bytes { data: got } if got == data)
        );
        tx.write_all(&frame).await.unwrap();
        assert!(
            matches!(read_input(&mut reader).await.unwrap(), TerminalInput::Bytes { data: got } if got == data)
        );
    }

    fn channel_for_open() -> (BusinessChannel, ChannelRequest) {
        use crate::business_channel::{ChannelClass, ChannelContext};
        use crate::forwarding::ChannelOrigin;

        let business = BusinessChannel::new(
            ChannelContext::new(Default::default()).unwrap(),
            ChannelClass::Terminal,
        );
        let sent = ChannelRequest::new(ChannelOrigin {
            connection: [7; 32],
            stream: 4,
        });
        (business, sent)
    }

    #[tokio::test]
    async fn lost_receipts_resume_the_last_attempt_with_one_deadline_until_ready() {
        let workspace = format!("mio-{}", "a".repeat(32));
        let target = AttachmentTarget::new(workspace.clone(), 120, 40).unwrap();
        let (business, original) = channel_for_open();
        let mut resumes = Vec::new();
        let (transport, (), confirmed) = target
            .confirm(
                &business,
                (0, (), original.clone()),
                None,
                &mut |at, previous: ChannelRequest| {
                    resumes.push((at, previous.generation));
                    ready(
                        previous
                            .next_attempt()
                            .map(|next| (next.generation, (), next))
                            .map_err(Into::into),
                    )
                },
                |(), wire, deadline| {
                    let TerminalRequest::AttachChannel {
                        workspace: opened,
                        columns,
                        rows,
                        channel,
                    } = wire
                    else {
                        panic!("recovery must attach, not create a workspace");
                    };
                    assert_eq!(opened, workspace);
                    assert_eq!((columns, rows), (120, 40));
                    assert_eq!(channel.id, original.id);
                    assert_eq!(channel.origin, original.origin);
                    assert_eq!(channel.resume, channel.generation > 0);
                    assert_eq!(deadline, business.recovery_deadline());
                    ready(match channel.generation {
                        0 | 1 => Err(OpenReceiptLost(io::ErrorKind::Interrupted.into()).into()),
                        2 => Ok(()),
                        _ => panic!("unexpected extra attempt"),
                    })
                },
            )
            .await
            .unwrap();
        let at = business.recovery_deadline().unwrap();
        assert_eq!(resumes, [(at, 0), (at, 1)]);
        assert_eq!((transport, confirmed.generation), (2, 2));
    }

    #[tokio::test]
    async fn confirmed_and_rejected_first_opens_never_redial() {
        use crate::business_channel::OpenBusy;

        let target = AttachmentTarget::new(format!("mio-{}", "a".repeat(32)), 80, 24).unwrap();
        for accepted in [true, false] {
            let (business, sent) = channel_for_open();
            let result = target
                .confirm(
                    &business,
                    ((), (), sent),
                    None,
                    &mut |_, _| async { panic!("only a lost Ready may retry") },
                    |(), _, deadline| {
                        assert_eq!(deadline, None);
                        ready(if accepted {
                            Ok(())
                        } else {
                            Err(OpenBusy.into())
                        })
                    },
                )
                .await;
            if accepted {
                assert!(result.is_ok());
            } else {
                assert!(matches!(result, Err(error) if error.is::<OpenBusy>()));
            }
            assert_eq!(business.recovery_deadline(), None);
        }
    }

    #[tokio::test]
    async fn normal_detach_waits_for_carriage_but_failed_io_stops_immediately() {
        let (finish, carried) = oneshot::channel::<Result<(), ChannelFailure>>();
        let mut settling = std::pin::pin!(finish_attachment(ready(true), async {
            carried.await.unwrap()
        }));
        assert!(futures_util::poll!(&mut settling).is_pending());
        finish.send(Ok(())).unwrap();
        assert!(settling.await);
        assert!(!finish_attachment(ready(true), ready(Err("receipt not carried".into()))).await);
        assert!(!finish_attachment(ready(false), pending()).await);
    }

    #[tokio::test]
    async fn carrier_ending_first_leaves_buffered_output_to_terminal_io() {
        for drained in [true, false] {
            let (finish, io) = oneshot::channel();
            let mut settling = std::pin::pin!(finish_attachment(
                async { io.await.unwrap() },
                ready(Err("carrier ended".into())),
            ));
            assert!(futures_util::poll!(&mut settling).is_pending());
            finish.send(drained).unwrap();
            assert_eq!(settling.await, drained);
        }
    }

    #[tokio::test]
    async fn detach_drains_backpressure_and_waits_for_owner_after_eof() {
        let cancel = CancellationToken::new();
        let (input, mut sent) = mpsc::channel(1);
        let (output, incoming) = mpsc::channel(1);
        let incoming = Mutex::new(incoming);
        let (finish, exited) = oneshot::channel::<()>();
        output
            .try_send(TerminalOutput::Bytes { data: vec![1] })
            .unwrap();
        let mut detach = std::pin::pin!(detach_attachment(
            &cancel,
            &incoming,
            input.send(TerminalInput::Detach),
            async { exited.await.unwrap() },
        ));
        assert!(futures_util::poll!(&mut detach).is_pending());
        assert!(matches!(sent.try_recv(), Ok(TerminalInput::Detach)));
        output.try_send(TerminalOutput::Detached).unwrap();
        drop(output);
        assert!(futures_util::poll!(&mut detach).is_pending());
        assert!(!cancel.is_cancelled());
        finish.send(()).unwrap();
        assert_eq!(detach.await, Ok(()));
    }

    #[tokio::test]
    async fn detach_of_cancelled_attachment_skips_send_and_does_not_need_eof() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let (_output, incoming) = mpsc::channel(1);
        let result = detach_attachment(
            &cancel,
            &Mutex::new(incoming),
            pending::<Result<(), ()>>(),
            ready(()),
        )
        .await;
        assert_eq!(result, Ok(()));
    }

    #[tokio::test]
    async fn dropping_detach_cancels_the_attachment_even_during_send() {
        let cancel = CancellationToken::new();
        let (_output, incoming) = mpsc::channel(1);
        let incoming = Mutex::new(incoming);
        {
            let mut detach = std::pin::pin!(detach_attachment(
                &cancel,
                &incoming,
                pending::<Result<(), ()>>(),
                pending(),
            ));
            assert!(futures_util::poll!(&mut detach).is_pending());
            assert!(!cancel.is_cancelled());
        }
        assert!(cancel.is_cancelled());
    }

    #[tokio::test]
    async fn detach_timeout_cancels_then_reports_whether_the_owner_settled() {
        let cancel = CancellationToken::new();
        let stuck = CancellationToken::new();
        let (_output, incoming) = mpsc::channel(1);
        let incoming = Mutex::new(incoming);
        let (_stuck_output, stuck_incoming) = mpsc::channel(1);
        let stuck_incoming = Mutex::new(stuck_incoming);
        let (settled, unsettled) = tokio::join!(
            detach_attachment(&cancel, &incoming, ready(Err(())), cancel.cancelled()),
            detach_attachment(&stuck, &stuck_incoming, ready(Ok::<_, ()>(())), pending()),
        );
        assert_eq!(
            settled,
            Err("terminal detach exceeded deadline; workspace retained")
        );
        assert_eq!(unsettled, Err("terminal cancelled owner did not settle"));
    }

    #[tokio::test]
    async fn detached_finishes_partial_input_before_receipt() {
        let (stream, mut outbound, mut inbound) = DataStream::local(8);
        let (send, outgoing) = tokio::sync::mpsc::channel(1);
        let (incoming, mut output) = output_queue();
        let payload = vec![b'Q'; MAX_BYTES];
        send.try_send(TerminalInput::Bytes {
            data: payload.clone(),
        })
        .unwrap();
        let cancel = CancellationToken::new();
        let consumer = consume_on_stream(
            stream,
            std::future::pending(),
            &cancel,
            outgoing,
            incoming,
            true,
        );
        let peer = async {
            assert_eq!(outbound.read_u32().await.unwrap() as usize, MAX_BYTES + 1);
            assert_eq!(outbound.read_u8().await.unwrap(), 1);
            let mut observed = vec![0; MAX_BYTES];
            outbound.read_exact(&mut observed[..16]).await.unwrap();
            // The eight-byte carrier cannot hold the remaining input. Complete
            // the opposite direction while its input record is partway written.
            inbound.write_u32(1).await.unwrap();
            inbound.write_u8(3).await.unwrap();
            assert!(output.recv().await.unwrap().detached());
            outbound.read_exact(&mut observed[16..]).await.unwrap();
            assert_eq!(observed, payload);
            assert_eq!(outbound.read_u32().await.unwrap(), 0);
            assert_eq!(outbound.read(&mut [0]).await.unwrap(), 0);
        };
        let (completed, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(consumer, peer)
        })
        .await
        .unwrap();
        assert!(completed);
    }
}

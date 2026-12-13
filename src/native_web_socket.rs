//! Bounded WebSocket ownership for the Web service; no general socket tunnel.
use super::{
    ClientError, DataStream, EndpointAddr, FlowOwner, MAX_FLOWS, NativeClient, NativeWeb,
    RequestHead, ResponseHead, ServiceTransport, connection_nominated_headers,
    should_forward_header, web,
};
use crate::web::WebSocketMessage;
use futures_util::{SinkExt, StreamExt};
use p2panda_core::VerifyingKey;
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

pub(super) struct SocketSlot {
    outgoing: mpsc::Sender<WebSocketMessage>,
    incoming: Mutex<mpsc::Receiver<WebSocketMessage>>,
    cancel: CancellationToken,
    outcome: Arc<std::sync::Mutex<Option<bool>>>,
}

fn http_origin(url: &str) -> Result<String, ClientError> {
    let mut url = url::Url::parse(url)?;
    let scheme = match url.scheme() {
        "ws" => "http",
        "wss" => "https",
        _ => return Err("WebSocket requires ws or wss".into()),
    };
    url.set_scheme(scheme)
        .map_err(|_| "invalid WebSocket URL")?;
    super::origin(url.as_str())
}
fn validate_target_message(message: &WebSocketMessage) -> Result<(), ClientError> {
    message.validate()?;
    if let WebSocketMessage::Close { code, .. } = message {
        if tokio_websockets::CloseCode::try_from(*code)?.is_reserved() {
            return Err("reserved WebSocket close code".into());
        }
    }
    Ok(())
}

fn target_message(message: WebSocketMessage) -> Result<tokio_websockets::Message, ClientError> {
    validate_target_message(&message)?;
    Ok(match message {
        WebSocketMessage::Text { text } => tokio_websockets::Message::text(text),
        WebSocketMessage::Binary { data } => tokio_websockets::Message::binary(data),
        WebSocketMessage::Close { code, reason } => {
            let code = tokio_websockets::CloseCode::try_from(code)?;
            tokio_websockets::Message::close(Some(code), &reason)
        }
    })
}

fn should_forward_socket_header(
    name: &str,
    nominated: &std::collections::BTreeSet<String>,
) -> bool {
    should_forward_header(name, nominated)
        && !matches!(
            name.to_ascii_lowercase().as_str(),
            "sec-websocket-key" | "sec-websocket-version"
        )
}

fn socket_forward_headers(headers: Vec<(String, String)>) -> Vec<(String, String)> {
    let nominated = connection_nominated_headers(
        headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    );
    headers
        .into_iter()
        .filter(|(name, _)| should_forward_socket_header(name, &nominated))
        .collect()
}

impl NativeWeb {
    pub(super) async fn serve_socket(
        &self,
        owner: &FlowOwner,
        connection: ServiceTransport,
        mut stream: DataStream,
        request: RequestHead,
    ) -> Result<(), ClientError> {
        self.phase(owner, "checking_socket_target");
        if request.method != "GET" {
            return Err("WebSocket requires GET".into());
        }
        self.authorized_client(owner, &http_origin(&request.url)?)?;
        let tls = self
            .state
            .lock()
            .unwrap()
            .tls
            .clone()
            .ok_or("Web service off")?;
        let connector = tokio_websockets::Connector::Rustls(tokio_rustls::TlsConnector::from(tls));
        let mut builder = tokio_websockets::ClientBuilder::new()
            .uri(&request.url)?
            .connector(&connector)
            .limits(
                tokio_websockets::Limits::default().max_payload_len(Some(web::MAX_SOCKET_MESSAGE)),
            );
        for (name, value) in socket_forward_headers(request.headers) {
            builder = builder.add_header(name.parse()?, value.parse()?)?;
        }
        self.phase(owner, "connecting_socket_target");
        let (socket, response) =
            tokio::time::timeout(Duration::from_secs(15), builder.connect()).await??;
        let headers = response
            .headers()
            .iter()
            .filter(|(name, _)| name.as_str() == "sec-websocket-protocol")
            .map(|(name, value)| Ok((name.to_string(), value.to_str()?.to_string())))
            .collect::<Result<Vec<_>, reqwest::header::ToStrError>>()?;
        web::write_head(
            &mut stream,
            &ResponseHead {
                url: request.url,
                status: 101,
                headers,
            },
        )
        .await?;
        self.phase(owner, "socket_duplex");
        let (mut output, mut input) = stream.split();
        let (mut target_send, mut target_receive) = socket.split();
        let acknowledged = connection.is_member();
        let target_closed = AtomicBool::new(false);
        // Keep each directional future alive across opposite-direction work.
        // DataReader::read_chunk is a multi-read operation; selecting a NEW
        // read on every message could discard a partially received record.
        let to_target = async {
            let mut sent_close = false;
            loop {
                let record = input.read_chunk().await?;
                if acknowledged && record.is_empty() && target_closed.load(Ordering::Acquire) {
                    return Ok::<_, ClientError>(());
                }
                let message = web::decode_socket_message(&record)?;
                let closed = message.is_close();
                if !sent_close && !target_closed.load(Ordering::Acquire) {
                    target_send.send(target_message(message)?).await?;
                }
                if closed {
                    if !acknowledged {
                        return Ok(());
                    }
                    sent_close = true;
                }
            }
        };
        let from_target = async {
            loop {
                let Some(message) = target_receive.next().await else {
                    return Err("WebSocket target ended without close".into());
                };
                let message = message?;
                let outgoing = if let Some(text) = message.as_text() {
                    Some(WebSocketMessage::Text {
                        text: text.to_owned(),
                    })
                } else if message.is_binary() {
                    Some(WebSocketMessage::Binary {
                        data: message.as_payload().to_vec(),
                    })
                } else if let Some((code, reason)) = message.as_close() {
                    Some(WebSocketMessage::Close {
                        code: code.into(),
                        reason: reason.into(),
                    })
                } else {
                    None
                };
                if let Some(message) = outgoing {
                    let closed = message.is_close();
                    if closed && acknowledged {
                        self.phase(owner, "awaiting_socket_receipt");
                        target_closed.store(true, Ordering::Release);
                    }
                    web::write_socket_message(&mut output, &message).await?;
                    if closed {
                        output.finish()?;
                        return Ok::<_, ClientError>(());
                    }
                }
            }
        };
        tokio::pin!(to_target, from_target);
        tokio::select! {
            result = &mut from_target => {
                result?;
                if acknowledged { tokio::time::timeout(Duration::from_secs(5), &mut to_target).await??; }
            },
            result = &mut to_target => { result?; tokio::time::timeout(Duration::from_secs(5), &mut from_target).await??; },
        }
        self.phase(owner, "awaiting_socket_receipt");
        if !acknowledged
            && !tokio::time::timeout(
                Duration::from_secs(5),
                connection.received(b"Web operation completed", std::future::pending()),
            )
            .await?
        {
            return Err("WebSocket consumer did not complete receipt".into());
        }
        Ok(())
    }
    fn socket(&self, id: &str) -> Result<Arc<SocketSlot>, ClientError> {
        self.state
            .lock()
            .unwrap()
            .sockets
            .get(&id.parse::<u64>()?)
            .cloned()
            .ok_or_else(|| "unknown WebSocket handle".into())
    }
    async fn socket_joined(&self, id: u64) {
        loop {
            let joined = self.joined.notified();
            tokio::pin!(joined);
            joined.as_mut().enable();
            if !self.state.lock().unwrap().flows.contains_key(&id) {
                return;
            }
            joined.await;
        }
    }
}

impl NativeClient {
    pub async fn open_web_socket(
        &self,
        address: EndpointAddr,
        url: String,
        headers: Vec<(String, String)>,
    ) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        http_origin(&url)?;
        let peer = VerifyingKey::from_bytes(address.id.as_bytes())?;
        let access = {
            let node = client_runtime.node.lock().await;
            client_runtime.services.lock().await.access(&node).await?
        };
        client_runtime.web.enforce_access(&access);
        if client_runtime.web.state.lock().unwrap().sockets.len() >= MAX_FLOWS {
            return Err("WebSocket handle limit reached".into());
        }
        let owner = client_runtime.web.claim(peer, false)?;
        let (connection, stream, ready) = tokio::select! {
            biased;
            _ = owner.cancel.cancelled() => return Err("WebSocket opening cancelled".into()),
            result = async {
                let connection = client_runtime.web.contact(&client_runtime.resources, &owner, address).await?;
                client_runtime.web.attach(&owner, connection.clone())?;
                let (stream, ready) = web::open_socket_on_stream(connection.stream(true).await?, url, headers).await?;
                Ok::<_, ClientError>((connection, stream, ready))
            } => result?,
        };
        let (sender, outgoing) = mpsc::channel(16);
        let (incoming, receiver) = mpsc::channel(16);
        let outcome = Arc::new(std::sync::Mutex::new(None));
        let id = owner.id;
        let slot = Arc::new(SocketSlot {
            outgoing: sender,
            incoming: Mutex::new(receiver),
            cancel: owner.cancel.clone(),
            outcome: outcome.clone(),
        });
        let mut tasks = client_runtime.web.tasks.lock().await;
        while tasks.try_join_next().is_some() {}
        {
            let mut state = client_runtime.web.state.lock().unwrap();
            if state.closed || state.sockets.len() >= MAX_FLOWS || owner.cancel.is_cancelled() {
                return Err("WebSocket opening cancelled".into());
            }
            state.sockets.insert(id, slot);
        }
        let runtime = client_runtime.web.clone();
        tasks.spawn(async move {
            let (mut writer, mut reader) = stream.split();
            let completed = tokio::select! {
                biased;
                _ = owner.cancel.cancelled() => false,
                result = web::consume_socket(
                    &mut writer, &mut reader, outgoing, &incoming, connection.is_member(),
                ) => result.is_ok(),
                _ = connection.closed() => false,
            };
            *outcome.lock().unwrap() = Some(completed);
            if completed {
                runtime.completed(&owner);
            }
        });
        Ok(
            json!({"id":id.to_string(),"headers":ready.headers,"max_message_bytes":web::MAX_SOCKET_MESSAGE}),
        )
    }
    pub async fn send_web_socket(
        &self,
        id: &str,
        message: WebSocketMessage,
    ) -> Result<(), ClientError> {
        let client_runtime = self.runtime();
        // Validate close codes before enqueueing, so an invalid caller value
        // cannot panic the upstream WebSocket library or end another flow.
        validate_target_message(&message)?;
        let slot = client_runtime.web.socket(id)?;
        tokio::select! {
            biased;
            _ = slot.cancel.cancelled() => Err("WebSocket ended".into()),
            result = slot.outgoing.send(message) => result.map_err(|_| "WebSocket ended".into()),
        }
    }
    pub async fn read_web_socket(&self, id: &str, timeout: Duration) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        if timeout > Duration::from_secs(5) {
            return Err("WebSocket read wait too long".into());
        }
        let slot = client_runtime.web.socket(id)?;
        let mut reader = slot.incoming.lock().await;
        match tokio::time::timeout(timeout, reader.recv()).await {
            Err(_) => Ok(json!({"pending":true,"closed":false})),
            Ok(Some(message)) => {
                Ok(json!({"pending":false,"closed":message.is_close(),"message":message}))
            }
            Ok(None) => Ok(
                json!({"pending":false,"closed":true,"failed":*slot.outcome.lock().unwrap() != Some(true)}),
            ),
        }
    }
    pub async fn close_web_socket(&self, id: &str) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        let slot = client_runtime.web.socket(id)?;
        let identifier = id.parse::<u64>()?;
        let closed = web::close_socket(
            &slot.cancel,
            &slot.outgoing,
            client_runtime.web.socket_joined(identifier),
            || {
                let mut state = client_runtime.web.state.lock().unwrap();
                if state
                    .sockets
                    .get(&identifier)
                    .is_some_and(|s| Arc::ptr_eq(s, &slot))
                {
                    state.sockets.remove(&identifier);
                }
            },
        )
        .await;
        closed?;
        Ok(json!({"closed":true,"failed":*slot.outcome.lock().unwrap() != Some(true)}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn abandoning_polled_close_retires_each_socket_before_owner_exit() {
        let temp = tempfile::tempdir().unwrap();
        let client = NativeClient::create_with_resources(
            temp.path().join("client"),
            std::net::Ipv4Addr::LOCALHOST,
            crate::resources::ResourceConfig::with_defaults(crate::resources::ResourceTable {
                revision: 1,
                resources: vec![],
            }),
        )
        .await
        .unwrap();
        let runtime = client.runtime();
        let web = &runtime.web;
        for id in 1..=MAX_FLOWS as u64 + 1 {
            let cancel = CancellationToken::new();
            let owner = FlowOwner {
                runtime: web.clone(),
                submitted: n0_future::time::Instant::now(),
                id,
                cancel: cancel.clone(),
            };
            let (outgoing, mut messages) = mpsc::channel(1);
            let slot = Arc::new(SocketSlot {
                outgoing,
                incoming: Mutex::new(mpsc::channel(1).1),
                cancel: cancel.clone(),
                outcome: Arc::default(),
            });
            {
                let mut state = web.state.lock().unwrap();
                state.flows.insert(
                    id,
                    super::super::Flow {
                        peer: VerifyingKey::from_bytes(client.address().id.as_bytes()).unwrap(),
                        provider: false,
                        origin: None,
                        connection: None,
                        cancel: cancel.clone(),
                        completed: false,
                        phase: "socket_duplex",
                    },
                );
                state.sockets.insert(id, slot);
            }
            let key = id.to_string();
            let close = client.close_web_socket(&key);
            assert_eq!(web.status()["socket_handles"], 1);
            assert!(futures_util::FutureExt::now_or_never(close).is_none());
            assert!(matches!(
                messages.try_recv(),
                Ok(WebSocketMessage::Close { .. })
            ));
            assert!(cancel.is_cancelled());
            assert_eq!(web.status()["socket_handles"], 0);
            drop(owner);
            assert_eq!(web.status()["active_flows"], 0);
        }
        drop(runtime);
        client.close().await.unwrap();
    }

    #[test]
    fn socket_upgrade_strips_connection_nominated_and_handshake_headers() {
        let headers = vec![
            (
                "Connection".into(),
                "Upgrade, X-Hop-Secret, X-Proxy-Tag".into(),
            ),
            ("Upgrade".into(), "websocket".into()),
            ("X-Hop-Secret".into(), "drop-me".into()),
            ("x-proxy-tag".into(), "drop-me-too".into()),
            (
                "Sec-WebSocket-Key".into(),
                "dGhlIHNhbXBsZSBub25jZQ==".into(),
            ),
            ("Sec-WebSocket-Version".into(), "13".into()),
            ("Sec-WebSocket-Protocol".into(), "chat".into()),
            ("Origin".into(), "https://app.example".into()),
            ("X-App-Token".into(), "keep-me".into()),
        ];
        let forwarded = socket_forward_headers(headers);
        assert_eq!(
            forwarded,
            vec![
                ("Sec-WebSocket-Protocol".into(), "chat".into()),
                ("Origin".into(), "https://app.example".into()),
                ("X-App-Token".into(), "keep-me".into()),
            ]
        );
    }
}

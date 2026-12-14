//! Real Browser Web consumption through the shared protocol and current gate.
//! No host listener/provider, management bridge or second ACL is introduced.
use super::member_services::{ServiceConnection as Connection, ServiceDials};
use super::*;
use crate::data_stream::DataStream;
use crate::web::{self, WebRequest, WebResponse, WebSocketMessage};
use futures_util::{FutureExt, future::LocalBoxFuture};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::{Rc, Weak},
};
use tokio::sync::{Mutex, Notify, mpsc};
use tokio_util::sync::CancellationToken;

const MAX_OPERATIONS: usize = 8;
#[derive(Default)]
pub(super) struct BrowserWeb {
    next: Cell<u64>,
    closed: Cell<bool>,
    active: RefCell<BTreeMap<u64, (CancellationToken, Option<Connection>)>>,
    requests: RefCell<BTreeMap<u64, Rc<RequestSlot>>>,
    responses: RefCell<BTreeMap<u64, Arc<web::ResponseSlot>>>,
    sockets: RefCell<BTreeMap<u64, Rc<Socket>>>,
    #[cfg(feature = "miocube-test-hooks")]
    next_socket_writer: Cell<Option<crate::data_stream::DataWriter>>,
    #[cfg(feature = "miocube-test-hooks")]
    receipt_probe: Cell<Option<tokio::io::DuplexStream>>,
    joined: Notify,
    // Node-lifetime storage; all dialers share it independently of Web owners.
    pub(super) service_dials: Rc<ServiceDials>,
    #[cfg(feature = "miocube-test-hooks")]
    dial_probe: RefCell<Option<Vec<serde_json::Value>>>,
}
pub(super) struct WebOwner(pub Rc<BrowserWeb>);
impl Drop for WebOwner {
    fn drop(&mut self) {
        self.0.cancel();
    }
}
struct OperationOwner {
    runtime: Weak<BrowserWeb>,
    id: u64,
    cancel: CancellationToken,
    connection: Option<Connection>,
    completed: Cell<bool>,
}
impl Drop for OperationOwner {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(connection) = &self.connection {
            if self.completed.get() {
                connection.close(0u32.into(), b"Web operation completed");
            } else {
                connection.close(1u32.into(), b"Web operation failed");
            }
        }
        if let Some(runtime) = self.runtime.upgrade() {
            runtime.active.borrow_mut().remove(&self.id);
            runtime.joined.notify_waiters();
        }
    }
}
struct Socket {
    outgoing: mpsc::Sender<WebSocketMessage>,
    incoming: Mutex<mpsc::Receiver<WebSocketMessage>>,
    cancel: CancellationToken,
    outcome: Rc<Cell<Option<bool>>>,
}
struct RequestSlot {
    cancel: CancellationToken,
    result: RefCell<Option<Result<WebResponse, String>>>,
    done: Cell<bool>,
    joined: Notify,
}
struct PreparedRequest<T = WebResponse> {
    id: u64,
    cancel: CancellationToken,
    exchange: LocalBoxFuture<'static, Result<T, JsValue>>,
}
impl BrowserWeb {
    fn claim(self: &Rc<Self>) -> Result<OperationOwner, JsValue> {
        if self.closed.get() || self.active.borrow().len() >= MAX_OPERATIONS {
            return Err(error("Web unavailable or busy"));
        }
        let id = self
            .next
            .get()
            .checked_add(1)
            .ok_or_else(|| error("Web identifier exhausted"))?;
        self.next.set(id);
        let cancel = CancellationToken::new();
        self.active.borrow_mut().insert(id, (cancel.clone(), None));
        Ok(OperationOwner {
            runtime: Rc::downgrade(self),
            id,
            cancel,
            connection: None,
            completed: Cell::new(false),
        })
    }
    fn attach(&self, owner: &mut OperationOwner, connection: Connection) -> Result<(), JsValue> {
        if owner.cancel.is_cancelled() || self.closed.get() {
            connection.close(1u32.into(), b"Web cancelled");
            return Err(error("Web cancelled"));
        }
        self.active
            .borrow_mut()
            .get_mut(&owner.id)
            .ok_or_else(rejected)?
            .1 = Some(connection.clone());
        #[cfg(feature = "miocube-test-hooks")]
        if let Some(probe) = self.dial_probe.borrow_mut().as_mut()
            && probe.len() < MAX_OPERATIONS
        {
            let status = connection.status();
            probe.push(serde_json::json!({
                "peer": status["peer"], "connection": status["connection"], "stream": status["stream"]
            }));
        }
        owner.connection = Some(connection);
        Ok(())
    }
    fn cancel(&self) {
        for response in self.responses.borrow().values() {
            response.cancel.cancel();
        }
        for (cancel, connection) in self.active.borrow().values() {
            cancel.cancel();
            if let Some(connection) = connection {
                connection.close(1u32.into(), b"Web stopped");
            }
        }
    }
    async fn stop(&self) {
        self.cancel();
        self.sockets.borrow_mut().clear();
        loop {
            let joined = self.joined.notified();
            if self.active.borrow().is_empty() {
                break;
            }
            joined.await;
        }
        self.requests.borrow_mut().clear();
        self.responses.borrow_mut().clear();
    }
    pub async fn close(&self) {
        self.closed.set(true);
        self.stop().await;
    }
    fn socket(&self, id: &str) -> Result<Rc<Socket>, JsValue> {
        self.sockets
            .borrow()
            .get(&id.parse::<u64>().map_err(error)?)
            .cloned()
            .ok_or_else(|| error("unknown WebSocket handle"))
    }
    async fn socket_joined(&self, id: u64) {
        loop {
            let joined = self.joined.notified();
            if !self.active.borrow().contains_key(&id) {
                return;
            }
            joined.await;
        }
    }
    async fn duplex(
        owner: OperationOwner,
        stream: crate::data_stream::DataStream,
        outgoing: mpsc::Receiver<WebSocketMessage>,
        incoming: mpsc::Sender<WebSocketMessage>,
        outcome: Rc<Cell<Option<bool>>>,
        #[cfg(feature = "miocube-test-hooks")] pressure: Option<crate::data_stream::DataWriter>,
    ) {
        let connection = owner
            .connection
            .as_ref()
            .expect("attached WebSocket connection");
        let (mut writer, mut reader) = stream.split();
        // Keep the real member stream alive. Only the post-upgrade write
        // direction is constrained in the remote-first pressure fixture.
        #[cfg(feature = "miocube-test-hooks")]
        let _member_writer = pressure.map(|blocked| std::mem::replace(&mut writer, blocked));
        let completed = tokio::select! {
            biased;
            _ = owner.cancel.cancelled() => false,
            result = web::consume_socket(
                &mut writer, &mut reader, outgoing, &incoming, connection.is_member(),
            ) => result.is_ok(),
            _ = connection.closed() => false,
        };
        owner.completed.set(completed);
        outcome.set(Some(completed));
    }
}
impl Drop for BrowserWeb {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(feature = "miocube-test-hooks")]
#[wasm_bindgen]
impl BrowserNetwork {
    /// Pause a single admitted dial until its owner is cancelled or expires.
    pub fn hold_next_web_dial(&self, peer: String) -> Result<(), JsValue> {
        self.web
            .service_dials
            .hold_web
            .set(Some(peer.parse().map_err(error)?));
        self.web.dial_probe.replace(Some(Vec::new()));
        Ok(())
    }

    pub fn web_dial_held(&self, id: String) -> Result<bool, JsValue> {
        let id = id.parse::<u64>().map_err(error)?;
        Ok(self.web.dial_probe.borrow().is_some()
            && self.web.service_dials.hold_web.get().is_none()
            && matches!(self.web.active.borrow().get(&id), Some((_, None))))
    }

    pub fn finish_web_dial_probe(&self) -> Result<String, JsValue> {
        self.web.service_dials.hold_web.set(None);
        serde_json::to_string(&self.web.dial_probe.take()).map_err(error)
    }

    pub fn hold_next_web_socket_receipt(&self) {
        // Even the empty record requires four length bytes. Leave space for
        // exactly one so the harness can prove a write actually started.
        let (stream, probe, _) = crate::data_stream::DataStream::local(1);
        self.web.next_socket_writer.set(Some(stream.split().0));
        self.web.receipt_probe.set(Some(probe));
    }

    pub async fn held_web_socket_receipt(&self) -> Result<Vec<u8>, JsValue> {
        use tokio::io::AsyncReadExt;

        let mut probe = self.web.receipt_probe.take().ok_or_else(rejected)?;
        let mut bytes = Vec::new();
        probe.read_to_end(&mut bytes).await.map_err(error)?;
        Ok(bytes)
    }
}

#[wasm_bindgen]
impl BrowserNetwork {
    pub fn web_status(&self) -> String {
        serde_json::json!({"provider":false,"native_listener":false,"available":!self.web.closed.get(),
            "active_operations":self.web.active.borrow().len(),"max_operations":MAX_OPERATIONS,
            "request_handles":self.web.requests.borrow().len()+self.web.responses.borrow().len(),"max_request_handles":MAX_OPERATIONS,
            "streaming_response_handles":self.web.responses.borrow().len(),"response_queue_capacity":web::RESPONSE_QUEUE_CAPACITY,
            "response_chunk_bytes":crate::data_stream::CHUNK_BYTES,
            "socket_handles":self.web.sockets.borrow().len(),"socket_queue_capacity":16,
            "max_response_bytes":web::MAX_BODY,"max_request_bytes":web::MAX_REQUEST_BODY,
            "max_socket_message_bytes":web::MAX_SOCKET_MESSAGE}).to_string()
    }
    pub async fn stop_web(&self) {
        self.web.stop().await;
    }
    pub async fn request_web(&self, peer: String, request: String) -> Result<String, JsValue> {
        let response = self
            .prepare_web_request(peer, request)
            .await?
            .exchange
            .await?;
        serde_json::to_string(&response).map_err(error)
    }
    /// Own one HTTP request without keeping the caller's control Promise pending.
    /// Completed responses retain a bounded handle until consumed or cancelled.
    pub async fn begin_web_request(
        &self,
        peer: String,
        request: String,
    ) -> Result<String, JsValue> {
        let prepared = self.prepare_web_request(peer, request).await?;
        if self.web.requests.borrow().len() + self.web.responses.borrow().len() >= MAX_OPERATIONS {
            return Err(error("Web request handle limit reached"));
        }
        let PreparedRequest {
            id,
            cancel,
            exchange,
        } = prepared;
        let slot = Rc::new(RequestSlot {
            cancel,
            result: RefCell::new(None),
            done: Cell::new(false),
            joined: Notify::new(),
        });
        self.web.requests.borrow_mut().insert(id, slot.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let result = exchange.await;
            *slot.result.borrow_mut() = Some(result.map_err(|_| "Web request failed".to_string()));
            slot.done.set(true);
            slot.joined.notify_waiters();
        });
        Ok(serde_json::json!({"id":id.to_string(),"pending":true}).to_string())
    }
    /// Consume only this completed handle. Unknown or already consumed IDs fail.
    pub fn web_request_result(&self, id: String) -> Result<String, JsValue> {
        let id = id.parse::<u64>().map_err(error)?;
        let mut requests = self.web.requests.borrow_mut();
        let slot = requests
            .get(&id)
            .ok_or_else(|| error("unknown Web request handle"))?;
        if !slot.done.get() {
            return Ok(serde_json::json!({"pending":true}).to_string());
        }
        let slot = requests.remove(&id).expect("checked Web request handle");
        drop(requests);
        let result = slot
            .result
            .borrow_mut()
            .take()
            .ok_or_else(|| error("Web request result unavailable"))?;
        match result {
            Ok(response) => {
                Ok(serde_json::json!({"pending":false,"response":response}).to_string())
            }
            Err(failure) => Err(error(failure)),
        }
    }
    /// Cancel and join this request owner; the node and other requests stay live.
    pub async fn cancel_web_request(&self, id: String) -> Result<String, JsValue> {
        let id = id.parse::<u64>().map_err(error)?;
        let response = self.web.responses.borrow_mut().remove(&id);
        if let Some(response) = response {
            response.cancel_and_join().await.map_err(error)?;
            return Ok(serde_json::json!({"cancelled":true,"joined":true}).to_string());
        }
        let slot = self
            .web
            .requests
            .borrow_mut()
            .remove(&id)
            .ok_or_else(|| error("unknown Web request handle"))?;
        slot.cancel.cancel();
        n0_future::time::timeout(Duration::from_secs(5), async {
            loop {
                let notified = slot.joined.notified();
                if slot.done.get() {
                    break;
                }
                notified.await;
            }
        })
        .await
        .map_err(|_| error("Web request cancelled owner did not finish"))?;
        Ok(serde_json::json!({"cancelled":true,"joined":true}).to_string())
    }

    /// Start a response with bounded chunk retention instead of a complete body.
    pub async fn begin_web_response(
        &self,
        peer: String,
        request: String,
    ) -> Result<String, JsValue> {
        let cancel = CancellationToken::new();
        let (slot, events) = web::ResponseSlot::new(cancel.clone());
        let prepared = self
            .prepare_web_operation(peer, request, move |stream, request, receipt| {
                async move {
                    let (response, mut body) = web::begin_response(stream, request, receipt)
                        .await
                        .map_err(error)?;
                    events
                        .send(web::ResponseEvent::Head { response })
                        .await
                        .map_err(error)?;
                    while let Some(body) = body.next().await.map_err(error)? {
                        events
                            .send(web::ResponseEvent::Chunk { body })
                            .await
                            .map_err(error)?;
                    }
                    events
                        .send(web::ResponseEvent::Finished)
                        .await
                        .map_err(error)?;
                    Ok(())
                }
                .boxed_local()
            })
            .await?;
        if self.web.requests.borrow().len() + self.web.responses.borrow().len() >= MAX_OPERATIONS {
            return Err(error("Web request handle limit reached"));
        }
        let PreparedRequest {
            id,
            cancel: operation_cancel,
            exchange,
        } = prepared;
        self.web.responses.borrow_mut().insert(id, slot.clone());
        wasm_bindgen_futures::spawn_local(async move {
            {
                let exchange = exchange.fuse();
                let stopped = cancel.cancelled().fuse();
                futures_util::pin_mut!(exchange, stopped);
                futures_util::select_biased! {
                    _ = stopped => operation_cancel.cancel(),
                    _ = exchange => {},
                }
            }
            slot.finish();
        });
        Ok(serde_json::json!({"id":id.to_string(),"pending":true}).to_string())
    }

    /// undefined = pending, string = head with tentative preview disposition,
    /// Uint8Array = bytes, null = successful EOF. Only after EOF may preview
    /// consumers act on the disposition. Location is relative to head.url.
    /// ResponseBody enforces MAX_BODY before queueing each binary chunk.
    pub async fn read_web_binary(&self, id: String) -> Result<JsValue, JsValue> {
        let id = id.parse::<u64>().map_err(error)?;
        let slot = self
            .web
            .responses
            .borrow()
            .get(&id)
            .cloned()
            .ok_or_else(rejected)?;
        match slot.read_event().await.map_err(error)? {
            None => Ok(JsValue::UNDEFINED),
            Some(web::ResponseEvent::Head { response }) => {
                let preview = match response.preview_disposition() {
                    Ok(web::PreviewDisposition::Body) => serde_json::json!({"kind":"body"}),
                    Ok(web::PreviewDisposition::Redirect { location }) => {
                        serde_json::json!({"kind":"redirect","location":location})
                    }
                    Err(_) => serde_json::json!({"kind":"invalid_redirect"}),
                };
                let mut head = serde_json::to_value(response).map_err(error)?;
                head["preview"] = preview;
                Ok(JsValue::from_str(&head.to_string()))
            }
            Some(web::ResponseEvent::Chunk { body }) => {
                Ok(js_sys::Uint8Array::from(body.as_slice()).into())
            }
            Some(event) => {
                self.web.responses.borrow_mut().remove(&id);
                if matches!(event, web::ResponseEvent::Finished) {
                    Ok(JsValue::NULL)
                } else {
                    Err(error("Web response failed"))
                }
            }
        }
    }

    /// Poll one response event. Finished/error retires this response handle.
    pub async fn read_web_response(&self, id: String) -> Result<String, JsValue> {
        let id = id.parse::<u64>().map_err(error)?;
        let slot = self
            .web
            .responses
            .borrow()
            .get(&id)
            .cloned()
            .ok_or_else(|| error("unknown Web response handle"))?;
        let (terminal, response) = slot.read().await;
        if terminal {
            self.web.responses.borrow_mut().remove(&id);
        }
        Ok(response.map_err(error)?.to_string())
    }
    pub async fn open_web_socket(
        &self,
        peer: String,
        url: String,
        headers: String,
    ) -> Result<String, JsValue> {
        #[cfg(feature = "miocube-test-hooks")]
        let pressure = self.web.next_socket_writer.take();
        let submitted = n0_future::time::Instant::now();
        self.require_device_ready()?;
        self.check_store().await?;
        if self.web.sockets.borrow().len() >= MAX_OPERATIONS
            || url.len() > 8192
            || headers.len() > web::MAX_HEADERS
        {
            return Err(error("WebSocket unavailable or input too large"));
        }
        let peer = peer.parse().map_err(error)?;
        let headers = serde_json::from_str(&headers).map_err(error)?;
        let address = self.service_target_address(peer)?;
        let dialer = self.service_dialer();
        let mut owner = self.web.claim()?;
        let cancel = owner.cancel.clone();
        let attempt = self.web_attempt(submitted, cancel.clone());
        let (stream, ready) = {
            let opening = async {
                let (connection, stream) =
                    dialer.open_stream(address, web::WEB_ALPN, attempt).await?;
                self.web.attach(&mut owner, connection)?;
                web::open_socket_on_stream(stream, url, headers)
                    .await
                    .map_err(error)
            }
            .fuse();
            let stop = cancel.cancelled().fuse();
            futures_util::pin_mut!(opening, stop);
            futures_util::select_biased! {
                _ = stop => return Err(error("WebSocket opening stopped")),
                result = opening => result?,
            }
        };
        if self.web.closed.get() || self.web.sockets.borrow().len() >= MAX_OPERATIONS {
            return Err(error("WebSocket opening stopped or handle limit reached"));
        }
        let (sender, outgoing) = mpsc::channel(16);
        let (incoming, receiver) = mpsc::channel(16);
        let id = owner.id;
        let outcome = Rc::new(Cell::new(None));
        self.web.sockets.borrow_mut().insert(
            id,
            Rc::new(Socket {
                outgoing: sender,
                incoming: Mutex::new(receiver),
                cancel,
                outcome: outcome.clone(),
            }),
        );
        wasm_bindgen_futures::spawn_local(BrowserWeb::duplex(
            owner,
            stream,
            outgoing,
            incoming,
            outcome,
            #[cfg(feature = "miocube-test-hooks")]
            pressure,
        ));
        Ok(serde_json::json!({"id":id.to_string(),"headers":ready.headers,"max_message_bytes":web::MAX_SOCKET_MESSAGE}).to_string())
    }
    pub async fn send_web_socket(&self, id: String, message: String) -> Result<(), JsValue> {
        if message.len() > web::MAX_SOCKET_MESSAGE * 6 + 1024 {
            return Err(error("WebSocket message too large"));
        }
        let message: WebSocketMessage = serde_json::from_str(&message).map_err(error)?;
        message.validate().map_err(error)?;
        if matches!(
            &message,
            WebSocketMessage::Close {
                code: 1004 | 1005 | 1006 | 1015,
                ..
            }
        ) {
            return Err(error("reserved WebSocket close code"));
        }
        let socket = self.web.socket(&id)?;
        let send = socket.outgoing.send(message).fuse();
        let stop = socket.cancel.cancelled().fuse();
        futures_util::pin_mut!(send, stop);
        futures_util::select_biased! { _ = stop => Err(error("WebSocket ended")), result = send => result.map_err(error) }
    }
    pub async fn read_web_socket(&self, id: String, timeout_ms: u32) -> Result<String, JsValue> {
        if timeout_ms > 5000 {
            return Err(error("WebSocket read wait too long"));
        }
        let socket = self.web.socket(&id)?;
        let mut receiver = socket.incoming.lock().await;
        let response = match n0_future::time::timeout(
            Duration::from_millis(timeout_ms as u64),
            receiver.recv(),
        )
        .await
        {
            Err(_) => serde_json::json!({"pending":true,"closed":false}),
            Ok(Some(message)) => {
                serde_json::json!({"pending":false,"closed":message.is_close(),"message":message})
            }
            Ok(None) => {
                serde_json::json!({"pending":false,"closed":true,"failed":socket.outcome.get() != Some(true)})
            }
        };
        Ok(response.to_string())
    }
    pub async fn close_web_socket(&self, id: String) -> Result<String, JsValue> {
        let socket = self.web.socket(&id)?;
        let identifier = id.parse::<u64>().map_err(error)?;
        let closed = web::close_socket(
            &socket.cancel,
            &socket.outgoing,
            self.web.socket_joined(identifier),
            || {
                let mut sockets = self.web.sockets.borrow_mut();
                if sockets
                    .get(&identifier)
                    .is_some_and(|s| Rc::ptr_eq(s, &socket))
                {
                    sockets.remove(&identifier);
                }
            },
        )
        .await;
        closed.map_err(error)?;
        Ok(
            serde_json::json!({"closed":true,"failed":socket.outcome.get() != Some(true)})
                .to_string(),
        )
    }
}

impl BrowserNetwork {
    fn web_attempt(
        &self,
        submitted: n0_future::time::Instant,
        cancel: tokio_util::sync::CancellationToken,
    ) -> crate::connection_coordinator::AttemptContext {
        let deadline =
            crate::connection_budget::contact_deadline_from(submitted, self.caller_budget, None);
        crate::connection_coordinator::AttemptContext::new(deadline, cancel)
    }

    async fn prepare_web_request(
        &self,
        peer: String,
        request: String,
    ) -> Result<PreparedRequest, JsValue> {
        self.prepare_web_operation(peer, request, |stream, request, receipt| {
            async move {
                web::request_on_stream(stream, request, receipt)
                    .await
                    .map_err(error)
            }
            .boxed_local()
        })
        .await
    }

    async fn prepare_web_operation<T: 'static>(
        &self,
        peer: String,
        request: String,
        receive: impl FnOnce(
            DataStream,
            WebRequest,
            bool,
        ) -> LocalBoxFuture<'static, Result<T, JsValue>>
        + 'static,
    ) -> Result<PreparedRequest<T>, JsValue> {
        let submitted = n0_future::time::Instant::now();
        self.require_device_ready()?;
        self.check_store().await?;
        if request.len() > web::MAX_REQUEST_BODY * 2 + web::MAX_HEADERS {
            return Err(error("Web request too large"));
        }
        let request: WebRequest = serde_json::from_str(&request).map_err(error)?;
        if request.body.len() > web::MAX_REQUEST_BODY {
            return Err(error("Web request body too large"));
        }
        let peer = peer.parse().map_err(error)?;
        let address = self.service_target_address(peer)?;
        let dialer = self.service_dialer();
        let runtime = self.web.clone();
        let mut owner = runtime.claim()?;
        let id = owner.id;
        let cancel = owner.cancel.clone();
        let attempt = self.web_attempt(submitted, cancel.clone());
        let stopping = cancel.clone();
        let exchange = async move {
            let work = async {
                let (connection, stream) =
                    dialer.open_stream(address, web::WEB_ALPN, attempt).await?;
                let receipt = connection.is_member();
                runtime.attach(&mut owner, connection)?;
                let response = receive(stream, request, receipt).await?;
                owner.completed.set(true);
                Ok(response)
            }
            .fuse();
            let stop = stopping.cancelled().fuse();
            futures_util::pin_mut!(work, stop);
            futures_util::select_biased! {
                _ = stop => Err(error("Web request stopped")),
                result = work => result,
            }
        }
        .boxed_local();
        Ok(PreparedRequest {
            id,
            cancel,
            exchange,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_a_pending_web_owner_only_cancels_its_own_dial() {
        let runtime = Rc::new(BrowserWeb::default());
        let first = runtime.claim().unwrap();
        let second = runtime.claim().unwrap();
        let cancelled = first.cancel.clone();
        drop(first);
        assert!(cancelled.is_cancelled());
        assert!(!second.cancel.is_cancelled());
        assert_eq!(runtime.active.borrow().len(), 1);
        assert!(runtime.active.borrow().contains_key(&second.id));
        runtime.cancel();
        assert!(second.cancel.is_cancelled());
        drop(second);
        assert!(runtime.active.borrow().is_empty());
    }
}

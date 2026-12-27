//! Browser WASM MQTT-over-WebSocket signaling adapter.
//!
//! Uses `miocube_core::mqtt_datagram` for zero-dependency MQTT 3.1.1 framing,
//! keyed blinded topic derivation, and optional `XChaCha20Poly1305` payload
//! encryption over the browser's native `WebSocket` API.

use std::{
    cell::RefCell,
    collections::VecDeque,
    io,
    rc::Rc,
    sync::Arc,
    task::{Context, Poll, Waker},
};

use futures_util::future::poll_fn;
use iroh::endpoint::transports::{CustomEndpoint, CustomSender, CustomTransport, RecvInfo, Transmit};
use iroh_base::CustomAddr;
use js_sys::{ArrayBuffer, Function, Uint8Array};
use miocube_core::mqtt_datagram::{
    self as wire, MqttConnectParams, MqttFacility, MqttPacket, QUEUE_DEPTH, Qualification, Route,
    Service, SideChannelKey,
};
use n0_watcher::{Direct, Watchable};
use send_wrapper::SendWrapper;
use serde::{Deserialize, Serialize};
use wasm_bindgen::{JsCast, JsValue, closure::Closure, prelude::wasm_bindgen};
use web_sys::{Event, MessageEvent};

const WS_READY_OPEN: u16 = 1;
const WS_MQTT_SUBPROTOCOL: &str = "mqtt";

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = WebSocket)]
    #[derive(Clone, Debug)]
    type JsWebSocket;

    #[wasm_bindgen(constructor, catch, js_class = "WebSocket")]
    fn new_with_protocol(url: &str, protocol: &str) -> Result<JsWebSocket, JsValue>;

    #[wasm_bindgen(method, setter = binaryType)]
    fn set_binary_type(this: &JsWebSocket, value: &str);

    #[wasm_bindgen(method, getter = readyState)]
    fn ready_state(this: &JsWebSocket) -> u16;

    #[wasm_bindgen(method, getter = bufferedAmount)]
    fn buffered_amount(this: &JsWebSocket) -> u32;

    #[wasm_bindgen(method, getter = protocol)]
    fn protocol(this: &JsWebSocket) -> String;

    #[wasm_bindgen(method, catch, js_name = send)]
    fn send_u8_array(this: &JsWebSocket, data: &[u8]) -> Result<(), JsValue>;

    #[wasm_bindgen(method, catch)]
    fn close(this: &JsWebSocket) -> Result<(), JsValue>;

    #[wasm_bindgen(method, setter = onopen)]
    fn set_onopen(this: &JsWebSocket, cb: Option<&Function>);

    #[wasm_bindgen(method, setter = onmessage)]
    fn set_onmessage(this: &JsWebSocket, cb: Option<&Function>);

    #[wasm_bindgen(method, setter = onerror)]
    fn set_onerror(this: &JsWebSocket, cb: Option<&Function>);

    #[wasm_bindgen(method, setter = onclose)]
    fn set_onclose(this: &JsWebSocket, cb: Option<&Function>);
}

fn js_error(err: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&err.to_string())
}

#[derive(Deserialize)]
struct ConnectRequest {
    facility: MqttFacility,
    #[serde(default)]
    disabled: Vec<String>,
    #[serde(default)]
    auth_token: Option<miocube_types::host_ipc::LocalApiSecret>,
    #[serde(default)]
    network_id_hex: Option<String>,
    #[serde(default)]
    secret_hex: Option<miocube_types::host_ipc::LocalApiSecret>,
    #[serde(default)]
    generation: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
struct TrafficReport {
    sent_packets: u64,
    sent_bytes: u64,
    received_packets: u64,
    received_bytes: u64,
    rejected_packets: u64,
    unsubscribe_sent: bool,
    disconnect_sent: bool,
}

struct State {
    service: Service,
    route: Route,
    key: Option<SideChannelKey>,
    auth_token: Option<miocube_types::host_ipc::LocalApiSecret>,
    qualification: Qualification,
    pending: Vec<u8>,
    incoming: VecDeque<(Route, Vec<u8>)>,
    wakers: Vec<Waker>,
    addresses: Watchable<Vec<CustomAddr>>,
    report: TrafficReport,
    error: Option<String>,
    closed: bool,
}

impl State {
    fn local_topic(&self) -> String {
        match &self.key {
            Some(k) => wire::blinded_route_topic(k, self.route),
            None => wire::topic(self.route),
        }
    }

    fn target_topic(&self, target: Route) -> String {
        match &self.key {
            Some(k) => wire::blinded_route_topic(k, target),
            None => wire::topic(target),
        }
    }

    fn wake_all(&mut self) {
        for waker in self.wakers.drain(..) {
            waker.wake();
        }
    }

    fn wait(&mut self, waker: &Waker) {
        if !self.wakers.iter().any(|existing| existing.will_wake(waker)) {
            self.wakers.push(waker.clone());
        }
    }

    fn withdraw(&mut self, reason: Option<String>) {
        if self.error.is_none() {
            self.error = reason;
        }
        self.closed = true;
        self.qualification.retire();
        let _ = self.addresses.set(Vec::new());
        self.wake_all();
    }

    fn send_raw(&self, socket: &JsWebSocket, bytes: &[u8]) -> Result<(), JsValue> {
        if socket.ready_state() != WS_READY_OPEN {
            return Err(js_error("MQTT WebSocket is not open"));
        }
        socket.send_u8_array(bytes)
    }

    fn on_open(&mut self, socket: &JsWebSocket) -> Result<(), JsValue> {
        let client_id = format!("mc-{}", hex::encode(rand::random::<[u8; 8]>()));
        let mut params = MqttConnectParams::new(client_id, 20);
        if let Some(token) = &self.auth_token {
            params.username = Some("miocube".into());
            params.password = Some(token.as_str().to_owned());
        }
        let wire_bytes = wire::encode_connect(&params).map_err(js_error)?;
        self.send_raw(socket, &wire_bytes)
    }

    fn on_bytes(&mut self, socket: &JsWebSocket, chunk: &[u8]) -> Result<(), JsValue> {
        self.pending.extend_from_slice(chunk);
        if self.pending.len() > wire::MAX_MQTT_PACKET * 2 {
            return Err(js_error("MQTT WebSocket buffer overflow"));
        }
        while let Some((packet, consumed)) =
            wire::decode_packet(&self.pending).map_err(js_error)?
        {
            self.pending.drain(..consumed);
            match packet {
                MqttPacket::ConnAck { return_code, .. } => {
                    self.qualification.connack(return_code).map_err(js_error)?;
                    self.qualification.subscribe().map_err(js_error)?;
                    let sub = wire::encode_subscribe(1, &self.local_topic()).map_err(js_error)?;
                    self.send_raw(socket, &sub)?;
                }
                MqttPacket::SubAck { return_codes, .. } => {
                    let code = return_codes.first().copied().unwrap_or(0x80);
                    self.qualification.suback(code).map_err(js_error)?;
                    let _ = self
                        .addresses
                        .set(vec![wire::address_for(Some(self.service), self.route)]);
                    self.wake_all();
                }
                MqttPacket::Publish { topic, payload, .. } => {
                    let expected = self.local_topic();
                    if topic != expected || !self.qualification.ready() {
                        continue;
                    }
                    let framed = match &self.key {
                        Some(k) => match k.open_payload(
                            b"miocube.mqtt.datagram.v2",
                            expected.as_bytes(),
                            &payload,
                        ) {
                            Ok(plain) => plain,
                            Err(_) => {
                                self.report.rejected_packets += 1;
                                continue;
                            }
                        },
                        None => payload,
                    };
                    match wire::decode_datagram(&framed) {
                        Ok((source, bytes)) if self.incoming.len() < QUEUE_DEPTH => {
                            self.report.received_packets += 1;
                            self.report.received_bytes += bytes.len() as u64;
                            self.incoming.push_back((source, bytes));
                            self.wake_all();
                        }
                        _ => {
                            self.report.rejected_packets += 1;
                        }
                    }
                }
                MqttPacket::PingResp | MqttPacket::UnsubAck { .. } | MqttPacket::PubAck { .. } => {}
                _ => {}
            }
        }
        Ok(())
    }

    fn send_datagram(
        &mut self,
        socket: &JsWebSocket,
        target: Route,
        bytes: &[u8],
    ) -> io::Result<()> {
        if !self.qualification.ready() || self.closed {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "MQTT subscription not ready",
            ));
        }
        let framed = wire::encode_datagram(self.route, bytes)?;
        let topic = self.target_topic(target);
        let payload = match &self.key {
            Some(k) => k.seal_payload(b"miocube.mqtt.datagram.v2", topic.as_bytes(), &framed)?,
            None => framed,
        };
        let packet = wire::encode_publish(&topic, &payload)?;
        self.send_raw(socket, &packet)
            .map_err(|err| io::Error::other(format!("{err:?}")))?;
        self.report.sent_packets += 1;
        self.report.sent_bytes += bytes.len() as u64;
        Ok(())
    }
}

/// Browser WASM MQTT signaling datagram handle exposed via `wasm-bindgen`.
#[wasm_bindgen]
pub struct BrowserMqttDatagram {
    socket: JsWebSocket,
    state: Rc<RefCell<State>>,
    onopen: Closure<dyn FnMut(Event)>,
    onmessage: Closure<dyn FnMut(MessageEvent)>,
    onerror: Closure<dyn FnMut(Event)>,
    onclose: Closure<dyn FnMut(Event)>,
}

#[wasm_bindgen]
impl BrowserMqttDatagram {
    #[wasm_bindgen(constructor)]
    pub fn connect(request_json: String) -> Result<BrowserMqttDatagram, JsValue> {
        let req: ConnectRequest = serde_json::from_str(&request_json).map_err(js_error)?;
        if req.disabled.contains(&req.facility.logical_id) {
            return Err(js_error("MQTT facility disabled by policy"));
        }
        let key = match (&req.network_id_hex, &req.secret_hex) {
            (Some(net_hex), Some(sec_hex)) => {
                let net: [u8; 32] = hex::decode(net_hex)
                    .map_err(js_error)?
                    .try_into()
                    .map_err(|_| js_error("network_id_hex must be 32 bytes"))?;
                let mut sec: [u8; 32] = hex::decode(sec_hex.as_str())
                    .map_err(js_error)?
                    .try_into()
                    .map_err(|_| js_error("secret_hex must be 32 bytes"))?;
                let derived = SideChannelKey::derive(&net, &sec, req.generation);
                sec.fill(0);
                Some(derived)
            }
            _ => None,
        };

        let socket = JsWebSocket::new_with_protocol(&req.facility.wss_url, WS_MQTT_SUBPROTOCOL)?;
        socket.set_binary_type("arraybuffer");

        let state = Rc::new(RefCell::new(State {
            service: blake3::hash(req.facility.logical_id.as_bytes()).as_bytes()[..16]
                .try_into()
                .expect("16-byte service tag"),
            route: rand::random(),
            key,
            auth_token: req.auth_token,
            qualification: Qualification::default(),
            pending: Vec::new(),
            incoming: VecDeque::new(),
            wakers: Vec::new(),
            addresses: Watchable::new(Vec::new()),
            report: TrafficReport::default(),
            error: None,
            closed: false,
        }));

        let open_state = state.clone();
        let open_socket = socket.clone();
        let onopen = Closure::new(move |_: Event| {
            let mut s = open_state.borrow_mut();
            if let Err(err) = s.on_open(&open_socket) {
                s.withdraw(Some(format!("{err:?}")));
                let _ = open_socket.close();
            }
        });

        let msg_state = state.clone();
        let msg_socket = socket.clone();
        let onmessage = Closure::new(move |event: MessageEvent| {
            if let Ok(buf) = event.data().dyn_into::<ArrayBuffer>() {
                let bytes = Uint8Array::new(&buf).to_vec();
                let mut s = msg_state.borrow_mut();
                if let Err(err) = s.on_bytes(&msg_socket, &bytes) {
                    s.withdraw(Some(format!("{err:?}")));
                    let _ = msg_socket.close();
                }
            }
        });

        let err_state = state.clone();
        let onerror = Closure::new(move |_: Event| {
            err_state
                .borrow_mut()
                .withdraw(Some("MQTT WebSocket error".into()));
        });

        let close_state = state.clone();
        let onclose = Closure::new(move |_: Event| {
            close_state
                .borrow_mut()
                .withdraw(Some("MQTT WebSocket closed".into()));
        });

        socket.set_onopen(Some(onopen.as_ref().unchecked_ref()));
        socket.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
        socket.set_onerror(Some(onerror.as_ref().unchecked_ref()));
        socket.set_onclose(Some(onclose.as_ref().unchecked_ref()));

        Ok(Self {
            socket,
            state,
            onopen,
            onmessage,
            onerror,
            onclose,
        })
    }

    pub async fn wait_ready(&self) -> Result<(), JsValue> {
        poll_fn(|cx| {
            let mut state = self.state.borrow_mut();
            if state.qualification.ready() {
                return Poll::Ready(Ok(()));
            }
            if state.closed {
                return Poll::Ready(Err(js_error(
                    state
                        .error
                        .as_deref()
                        .unwrap_or("MQTT WebSocket closed before ready"),
                )));
            }
            state.wait(cx.waker());
            Poll::Pending
        })
        .await
    }

    pub fn route(&self) -> Result<String, JsValue> {
        let state = self.state.borrow();
        if !state.qualification.ready() {
            return Err(js_error("MQTT route not ready"));
        }
        Ok(hex::encode(
            wire::address_for(Some(state.service), state.route).data(),
        ))
    }

    pub fn send(&self, destination: String, bytes: Vec<u8>) -> Result<(), JsValue> {
        let mut state = self.state.borrow_mut();
        let dest = hex::decode(destination).map_err(js_error)?;
        let addr = CustomAddr::from_parts(wire::TRANSPORT_ID, &dest);
        let target = wire::route_from_addr(&addr, Some(state.service)).map_err(js_error)?;
        state.send_datagram(&self.socket, target, &bytes).map_err(js_error)
    }

    pub async fn receive(&self) -> Result<String, JsValue> {
        poll_fn(|cx| {
            let mut state = self.state.borrow_mut();
            if state.closed {
                return Poll::Ready(Err(js_error("MQTT WebSocket closed")));
            }
            if let Some((source, bytes)) = state.incoming.pop_front() {
                return Poll::Ready(Ok(serde_json::json!({
                    "source": hex::encode(wire::address_for(Some(state.service), source).data()),
                    "bytes": hex::encode(bytes),
                })
                .to_string()));
            }
            state.wait(cx.waker());
            Poll::Pending
        })
        .await
    }

    pub fn diagnostics(&self) -> String {
        let state = self.state.borrow();
        serde_json::json!({
            "ready": state.qualification.ready(),
            "closed": state.closed,
            "route": state.qualification.ready().then(|| {
                hex::encode(wire::address_for(Some(state.service), state.route).data())
            }),
            "queued_packets": state.incoming.len(),
            "pending_bytes": state.pending.len(),
            "buffered_bytes": self.socket.buffered_amount(),
            "protocol": self.socket.protocol(),
            "traffic": state.report,
        })
        .to_string()
    }

    pub fn close(&self) {
        let mut state = self.state.borrow_mut();
        if !state.closed
            && state.qualification.connected()
            && self.socket.ready_state() == WS_READY_OPEN
        {
            if let Ok(unsub) = wire::encode_unsubscribe(2, &state.local_topic()) {
                state.report.unsubscribe_sent = state.send_raw(&self.socket, &unsub).is_ok();
            }
            state.report.disconnect_sent =
                state.send_raw(&self.socket, &wire::encode_disconnect()).is_ok();
        }
        state.withdraw(None);
        self.socket.set_onopen(None);
        self.socket.set_onmessage(None);
        self.socket.set_onerror(None);
        self.socket.set_onclose(None);
        let _ = self.socket.close();
    }
}

impl Drop for BrowserMqttDatagram {
    fn drop(&mut self) {
        self.close();
        let _ = (&self.onopen, &self.onmessage, &self.onerror, &self.onclose);
    }
}

/// Thread-affine iroh [`CustomTransport`] adapter over [`BrowserMqttDatagram`].
#[allow(dead_code)]
#[derive(Clone)]
pub(crate) struct BrowserMqttTransport {
    carrier: Arc<SendWrapper<Rc<BrowserMqttDatagram>>>,
    resource: iroh::RelayUrl,
}

impl std::fmt::Debug for BrowserMqttTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserMqttTransport")
            .field("resource", &self.resource)
            .finish_non_exhaustive()
    }
}

#[allow(dead_code)]
impl BrowserMqttTransport {
    pub(crate) fn new(facility: &MqttFacility, disabled: &[String]) -> Result<Self, JsValue> {
        let carrier = BrowserMqttDatagram::connect(
            serde_json::json!({"facility": facility, "disabled": disabled}).to_string(),
        )?;
        Ok(Self {
            carrier: Arc::new(SendWrapper::new(Rc::new(carrier))),
            resource: facility.wss_url.parse().map_err(js_error)?,
        })
    }

    pub(crate) async fn wait_ready(&self) -> Result<(), JsValue> {
        self.carrier.wait_ready().await
    }

    pub(crate) fn route(&self) -> Result<CustomAddr, JsValue> {
        Ok(CustomAddr::from_parts(
            wire::TRANSPORT_ID,
            &hex::decode(self.carrier.route()?).map_err(js_error)?,
        ))
    }

    pub(crate) fn diagnostics(&self) -> String {
        self.carrier.diagnostics()
    }

    pub(crate) fn close(&self) {
        self.carrier.close();
    }
}

impl CustomTransport for BrowserMqttTransport {
    fn resource(&self) -> Option<(iroh::RelayUrl, iroh::endpoint::RelayResourceUse)> {
        Some((
            self.resource.clone(),
            iroh::endpoint::RelayResourceUse::Signaling,
        ))
    }

    fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
        Ok(Box::new(BrowserMqttEndpoint(self.carrier.clone())))
    }
}

struct BrowserMqttEndpoint(Arc<SendWrapper<Rc<BrowserMqttDatagram>>>);

impl std::fmt::Debug for BrowserMqttEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BrowserMqttEndpoint")
    }
}

impl CustomEndpoint for BrowserMqttEndpoint {
    fn watch_local_addrs(&self) -> Direct<Vec<CustomAddr>> {
        self.0.state.borrow().addresses.watch()
    }

    fn create_sender(&self) -> Arc<dyn CustomSender> {
        Arc::new(BrowserMqttSender(self.0.clone()))
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        infos: &mut [RecvInfo],
    ) -> Poll<io::Result<usize>> {
        if bufs.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let mut state = self.0.state.borrow_mut();
        while let Some((source, bytes)) = state.incoming.pop_front() {
            if bytes.len() > bufs[0].len() {
                continue;
            }
            bufs[0][..bytes.len()].copy_from_slice(&bytes);
            metas[0] = noq_udp::RecvMeta::default();
            metas[0].len = bytes.len();
            metas[0].stride = bytes.len();
            infos[0] = RecvInfo::new(
                wire::address_for(Some(state.service), source),
                Some(wire::address_for(Some(state.service), state.route)),
            );
            return Poll::Ready(Ok(1));
        }
        if state.closed {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "MQTT WebSocket closed",
            )));
        }
        state.wait(cx.waker());
        Poll::Pending
    }
}

struct BrowserMqttSender(Arc<SendWrapper<Rc<BrowserMqttDatagram>>>);

impl std::fmt::Debug for BrowserMqttSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BrowserMqttSender")
    }
}

impl CustomSender for BrowserMqttSender {
    fn is_valid_send_addr(&self, addr: &CustomAddr) -> bool {
        let state = self.0.state.borrow();
        wire::route_from_addr(addr, Some(state.service)).is_ok()
    }

    fn can_bootstrap_connection(&self, addr: &CustomAddr) -> bool {
        let state = self.0.state.borrow();
        wire::route_from_addr(addr, Some(state.service)).is_ok()
            && state.qualification.ready()
            && !state.closed
    }

    fn poll_send(
        &self,
        _cx: &mut Context<'_>,
        dst: &CustomAddr,
        _src: Option<&CustomAddr>,
        transmit: &Transmit<'_>,
    ) -> Poll<io::Result<()>> {
        let mut state = self.0.state.borrow_mut();
        let target = match wire::route_from_addr(dst, Some(state.service)) {
            Ok(target) => target,
            Err(err) => return Poll::Ready(Err(err)),
        };
        Poll::Ready(state.send_datagram(&self.0.socket, target, transmit.contents))
    }
}

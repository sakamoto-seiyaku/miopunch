//! Browser WASM IRC-over-WebSocket (`text.ircv3.net`) signaling adapter.
//!
//! Uses `miocube_core::irc_datagram` for IRC registration, ISUPPORT/JOIN
//! qualification, bounded `MIR2` fragmentation/reassembly, and optional
//! `XChaCha20Poly1305` blinded-channel contact signaling.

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
use js_sys::Function;
use miocube_core::irc_datagram::{
    self as wire, IrcFacility, Profile, QUEUE_DEPTH, Qualification, Reassembly, Route, Service,
};
use n0_watcher::{Direct, Watchable};
use send_wrapper::SendWrapper;
use serde::{Deserialize, Serialize};
use wasm_bindgen::{JsCast, JsValue, closure::Closure, prelude::wasm_bindgen};
use web_sys::{Event, MessageEvent};

const WS_READY_OPEN: u16 = 1;
const WS_IRC_SUBPROTOCOL: &str = "text.ircv3.net";

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = WebSocket)]
    #[derive(Clone, Debug)]
    type JsWebSocket;

    #[wasm_bindgen(constructor, catch, js_class = "WebSocket")]
    fn new_with_protocol(url: &str, protocol: &str) -> Result<JsWebSocket, JsValue>;

    #[wasm_bindgen(method, getter = readyState)]
    fn ready_state(this: &JsWebSocket) -> u16;

    #[wasm_bindgen(method, getter = bufferedAmount)]
    fn buffered_amount(this: &JsWebSocket) -> u32;

    #[wasm_bindgen(method, getter = protocol)]
    fn protocol(this: &JsWebSocket) -> String;

    #[wasm_bindgen(method, catch, js_name = send)]
    fn send_str(this: &JsWebSocket, data: &str) -> Result<(), JsValue>;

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

fn now_ms() -> u64 {
    web_sys::window()
        .and_then(|w| w.performance())
        .map(|p| p.now() as u64)
        .unwrap_or(0)
}

#[derive(Deserialize)]
struct ConnectRequest {
    facility: IrcFacility,
    #[serde(default)]
    profile: Profile,
    #[serde(default)]
    disabled: Vec<String>,
    #[serde(default)]
    auth_token: Option<miocube_types::host_ipc::LocalApiSecret>,
}

#[derive(Clone, Debug, Default, Serialize)]
struct TrafficReport {
    sent_packets: u64,
    sent_fragments: u64,
    received_packets: u64,
    received_bytes: u64,
    rejected_packets: u64,
    pong_sent: u64,
    part_sent: bool,
    quit_sent: bool,
}

struct QueuedOutbound {
    target: Route,
    bytes: Vec<u8>,
    queued_ms: u64,
}

struct State {
    service: Service,
    route: Route,
    nick: String,
    channel: String,
    auth_token: Option<miocube_types::host_ipc::LocalApiSecret>,
    profile: Profile,
    bounded_attempt: bool,
    started_ms: u64,
    qualification: Qualification,
    reassembly: Reassembly,
    outbound: VecDeque<QueuedOutbound>,
    active_fragments: VecDeque<String>,
    next_fragment_ms: u64,
    incoming: VecDeque<(Route, Vec<u8>)>,
    wakers: Vec<Waker>,
    addresses: Watchable<Vec<CustomAddr>>,
    report: TrafficReport,
    error: Option<String>,
    timer: Option<i32>,
    closed: bool,
}

impl State {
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

    fn clear_timer(&mut self) {
        if let Some(handle) = self.timer.take()
            && let Some(window) = web_sys::window()
        {
            window.clear_interval_with_handle(handle);
        }
    }

    fn withdraw(&mut self, reason: Option<String>) {
        if self.error.is_none() {
            self.error = reason;
        }
        self.closed = true;
        self.clear_timer();
        self.qualification.retire();
        let _ = self.addresses.set(Vec::new());
        self.wake_all();
    }

    fn send_line(&self, socket: &JsWebSocket, line: &str) -> Result<(), JsValue> {
        if socket.ready_state() != WS_READY_OPEN {
            return Err(js_error("IRC WebSocket is not open"));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        socket.send_str(trimmed)
    }

    fn on_open(&mut self, socket: &JsWebSocket) -> Result<(), JsValue> {
        if let Some(token) = &self.auth_token {
            let pass = wire::encode_pass(token.as_str()).map_err(js_error)?;
            self.send_line(socket, &pass)?;
        }
        let nick_line = wire::encode_nick(&self.nick).map_err(js_error)?;
        let user_line = wire::encode_user(&self.nick, "miocube").map_err(js_error)?;
        self.send_line(socket, &nick_line)?;
        self.send_line(socket, &user_line)
    }

    fn on_message(&mut self, socket: &JsWebSocket, payload: &str) -> Result<(), JsValue> {
        let now = now_ms().saturating_sub(self.started_ms);
        for raw_line in payload.split('\n') {
            let clean = raw_line.trim_end_matches('\r');
            if clean.is_empty() {
                continue;
            }
            let Ok(parsed) = wire::parse_line(clean) else {
                continue;
            };
            let was_ready = self.qualification.ready;
            let replies = self
                .qualification
                .receive(&parsed, &self.nick, &self.channel)
                .map_err(js_error)?;
            for reply in replies {
                if reply.starts_with("PONG ") {
                    self.report.pong_sent += 1;
                }
                self.send_line(socket, &reply)?;
            }
            if !was_ready && self.qualification.ready {
                let _ = self
                    .addresses
                    .set(vec![wire::address_for(Some(self.service), self.route)]);
                self.wake_all();
            }
            if self.qualification.ready
                && parsed.command == "PRIVMSG"
                && parsed
                    .args
                    .first()
                    .is_some_and(|ch| ch.eq_ignore_ascii_case(&self.channel))
                && let Some((source, bytes)) =
                    self.reassembly.receive(parsed.trailing, self.route, now)
            {
                if self.incoming.len() < QUEUE_DEPTH {
                    self.report.received_packets += 1;
                    self.report.received_bytes += bytes.len() as u64;
                    self.incoming.push_back((source, bytes));
                    self.wake_all();
                } else {
                    self.report.rejected_packets += 1;
                }
            }
        }
        Ok(())
    }

    fn tick(&mut self, socket: &JsWebSocket) -> Result<(), JsValue> {
        if self.closed {
            return Ok(());
        }
        let now = now_ms().saturating_sub(self.started_ms);
        self.reassembly.expire(now);
        if self.bounded_attempt && now > self.profile.attempt_ms {
            return Err(js_error("IRC bounded attempt deadline expired"));
        }
        if !self.qualification.ready {
            return Ok(());
        }
        if self.active_fragments.is_empty() {
            while let Some(item) = self.outbound.pop_front() {
                if now.saturating_sub(item.queued_ms) > self.profile.queue_ttl_ms {
                    self.report.rejected_packets += 1;
                    continue;
                }
                let cap = self
                    .qualification
                    .fragment_capacity(&self.channel)
                    .map_err(js_error)?;
                let parts = wire::fragments_with_capacity(
                    item.target,
                    self.route,
                    rand::random(),
                    &item.bytes,
                    cap,
                )
                .map_err(js_error)?;
                self.active_fragments = parts.into();
                break;
            }
        }
        if now >= self.next_fragment_ms
            && let Some(part) = self.active_fragments.pop_front()
        {
            let line = self
                .qualification
                .privmsg_line(&self.channel, &part)
                .map_err(js_error)?;
            self.send_line(socket, &line)?;
            self.report.sent_fragments += 1;
            let pacing = self.qualification.fragment_interval_ms(&self.profile);
            self.next_fragment_ms = now.saturating_add(pacing);
            if self.active_fragments.is_empty() {
                self.report.sent_packets += 1;
            }
        }
        Ok(())
    }

    fn enqueue_datagram(&mut self, target: Route, bytes: &[u8]) -> io::Result<()> {
        if !self.qualification.ready || self.closed {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "IRC channel not ready",
            ));
        }
        if bytes.is_empty() || bytes.len() > wire::MAX_DATAGRAM {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid IRC datagram size",
            ));
        }
        if self.outbound.len() >= QUEUE_DEPTH {
            self.report.rejected_packets += 1;
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "IRC outbound queue full",
            ));
        }
        let queued_ms = now_ms().saturating_sub(self.started_ms);
        self.outbound.push_back(QueuedOutbound {
            target,
            bytes: bytes.to_vec(),
            queued_ms,
        });
        Ok(())
    }
}

/// Browser WASM IRC signaling datagram handle exposed via `wasm-bindgen`.
#[wasm_bindgen]
pub struct BrowserIrcDatagram {
    socket: JsWebSocket,
    state: Rc<RefCell<State>>,
    onopen: Closure<dyn FnMut(Event)>,
    onmessage: Closure<dyn FnMut(MessageEvent)>,
    onerror: Closure<dyn FnMut(Event)>,
    onclose: Closure<dyn FnMut(Event)>,
    tick: Closure<dyn FnMut()>,
}

#[wasm_bindgen]
impl BrowserIrcDatagram {
    #[wasm_bindgen(constructor)]
    pub fn connect(request_json: String) -> Result<BrowserIrcDatagram, JsValue> {
        Self::connect_inner(request_json, false)
    }

    pub async fn wait_ready(&self) -> Result<(), JsValue> {
        poll_fn(|cx| {
            let mut state = self.state.borrow_mut();
            if state.qualification.ready {
                return Poll::Ready(Ok(()));
            }
            if state.closed {
                return Poll::Ready(Err(js_error(
                    state
                        .error
                        .as_deref()
                        .unwrap_or("IRC WebSocket closed before ready"),
                )));
            }
            state.wait(cx.waker());
            Poll::Pending
        })
        .await
    }

    pub fn route(&self) -> Result<String, JsValue> {
        let state = self.state.borrow();
        if !state.qualification.ready {
            return Err(js_error("IRC route not ready"));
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
        state.enqueue_datagram(target, &bytes).map_err(js_error)
    }

    pub async fn receive(&self) -> Result<String, JsValue> {
        poll_fn(|cx| {
            let mut state = self.state.borrow_mut();
            if state.closed {
                return Poll::Ready(Err(js_error("IRC WebSocket closed")));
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
            "ready": state.qualification.ready,
            "closed": state.closed,
            "route": state.qualification.ready.then(|| {
                hex::encode(wire::address_for(Some(state.service), state.route).data())
            }),
            "queued_packets": state.incoming.len(),
            "buffered_bytes": self.socket.buffered_amount(),
            "protocol": self.socket.protocol(),
            "traffic": state.report,
        })
        .to_string()
    }

    pub fn close(&self) {
        let mut state = self.state.borrow_mut();
        if !state.closed
            && state.qualification.registered
            && self.socket.ready_state() == WS_READY_OPEN
        {
            if let Ok(part) = wire::encode_part(&state.channel, "closed") {
                state.report.part_sent = state.send_line(&self.socket, &part).is_ok();
            }
            if let Ok(quit) = wire::encode_quit("closed") {
                state.report.quit_sent = state.send_line(&self.socket, &quit).is_ok();
            }
        }
        state.withdraw(None);
        self.socket.set_onopen(None);
        self.socket.set_onmessage(None);
        self.socket.set_onerror(None);
        self.socket.set_onclose(None);
        let _ = self.socket.close();
    }
}

impl BrowserIrcDatagram {
    fn connect_inner(request_json: String, bounded_attempt: bool) -> Result<Self, JsValue> {
        let req: ConnectRequest = serde_json::from_str(&request_json).map_err(js_error)?;
        if req.disabled.contains(&req.facility.logical_id) {
            return Err(js_error("IRC facility disabled by policy"));
        }
        req.profile.validate().map_err(js_error)?;

        let socket = JsWebSocket::new_with_protocol(&req.facility.wss_url, WS_IRC_SUBPROTOCOL)?;
        let reassembly = Reassembly::new(req.profile.clone()).map_err(js_error)?;
        let state = Rc::new(RefCell::new(State {
            service: blake3::hash(req.facility.logical_id.as_bytes()).as_bytes()[..16]
                .try_into()
                .expect("16-byte service tag"),
            route: rand::random(),
            nick: wire::blinded_nick(rand::random()),
            channel: req.facility.channel,
            auth_token: req.auth_token,
            profile: req.profile,
            bounded_attempt,
            started_ms: now_ms(),
            qualification: Qualification::default(),
            reassembly,
            outbound: VecDeque::new(),
            active_fragments: VecDeque::new(),
            next_fragment_ms: 0,
            incoming: VecDeque::new(),
            wakers: Vec::new(),
            addresses: Watchable::new(Vec::new()),
            report: TrafficReport::default(),
            error: None,
            timer: None,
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
            if let Some(text) = event.data().as_string() {
                let mut s = msg_state.borrow_mut();
                if let Err(err) = s.on_message(&msg_socket, &text) {
                    s.withdraw(Some(format!("{err:?}")));
                    let _ = msg_socket.close();
                }
            }
        });

        let err_state = state.clone();
        let onerror = Closure::new(move |_: Event| {
            err_state
                .borrow_mut()
                .withdraw(Some("IRC WebSocket error".into()));
        });

        let close_state = state.clone();
        let onclose = Closure::new(move |_: Event| {
            close_state
                .borrow_mut()
                .withdraw(Some("IRC WebSocket closed".into()));
        });

        let tick_state = state.clone();
        let tick_socket = socket.clone();
        let tick = Closure::new(move || {
            let mut s = tick_state.borrow_mut();
            if let Err(err) = s.tick(&tick_socket) {
                s.withdraw(Some(format!("{err:?}")));
                let _ = tick_socket.close();
            }
        });

        socket.set_onopen(Some(onopen.as_ref().unchecked_ref()));
        socket.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
        socket.set_onerror(Some(onerror.as_ref().unchecked_ref()));
        socket.set_onclose(Some(onclose.as_ref().unchecked_ref()));

        let timer = match web_sys::window()
            .ok_or_else(|| js_error("browser Window missing"))
            .and_then(|window| {
                window.set_interval_with_callback_and_timeout_and_arguments_0(
                    tick.as_ref().unchecked_ref(),
                    10,
                )
            }) {
            Ok(timer) => timer,
            Err(err) => {
                socket.set_onopen(None);
                socket.set_onmessage(None);
                socket.set_onerror(None);
                socket.set_onclose(None);
                let _ = socket.close();
                return Err(err);
            }
        };
        state.borrow_mut().timer = Some(timer);

        Ok(Self {
            socket,
            state,
            onopen,
            onmessage,
            onerror,
            onclose,
            tick,
        })
    }
}

impl Drop for BrowserIrcDatagram {
    fn drop(&mut self) {
        self.close();
        let _ = (
            &self.onopen,
            &self.onmessage,
            &self.onerror,
            &self.onclose,
            &self.tick,
        );
    }
}

/// Thread-affine iroh [`CustomTransport`] adapter over [`BrowserIrcDatagram`].
#[allow(dead_code)]
#[derive(Clone)]
pub(crate) struct BrowserIrcTransport {
    carrier: Arc<SendWrapper<Rc<BrowserIrcDatagram>>>,
    resource: iroh::RelayUrl,
}

impl std::fmt::Debug for BrowserIrcTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserIrcTransport")
            .field("resource", &self.resource)
            .finish_non_exhaustive()
    }
}

#[allow(dead_code)]
impl BrowserIrcTransport {
    pub(crate) fn new(
        facility: &IrcFacility,
        profile: &Profile,
        disabled: &[String],
        bounded_attempt: bool,
    ) -> Result<Self, JsValue> {
        let carrier = BrowserIrcDatagram::connect_inner(
            serde_json::json!({
                "facility": facility,
                "profile": profile,
                "disabled": disabled,
            })
            .to_string(),
            bounded_attempt,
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

impl CustomTransport for BrowserIrcTransport {
    fn resource(&self) -> Option<(iroh::RelayUrl, iroh::endpoint::RelayResourceUse)> {
        Some((
            self.resource.clone(),
            iroh::endpoint::RelayResourceUse::Signaling,
        ))
    }

    fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
        Ok(Box::new(BrowserIrcEndpoint(self.carrier.clone())))
    }
}

struct BrowserIrcEndpoint(Arc<SendWrapper<Rc<BrowserIrcDatagram>>>);

impl std::fmt::Debug for BrowserIrcEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BrowserIrcEndpoint")
    }
}

impl CustomEndpoint for BrowserIrcEndpoint {
    fn watch_local_addrs(&self) -> Direct<Vec<CustomAddr>> {
        self.0.state.borrow().addresses.watch()
    }

    fn create_sender(&self) -> Arc<dyn CustomSender> {
        Arc::new(BrowserIrcSender(self.0.clone()))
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
                "IRC WebSocket closed",
            )));
        }
        state.wait(cx.waker());
        Poll::Pending
    }
}

struct BrowserIrcSender(Arc<SendWrapper<Rc<BrowserIrcDatagram>>>);

impl std::fmt::Debug for BrowserIrcSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BrowserIrcSender")
    }
}

impl CustomSender for BrowserIrcSender {
    fn is_valid_send_addr(&self, addr: &CustomAddr) -> bool {
        let state = self.0.state.borrow();
        wire::route_from_addr(addr, Some(state.service)).is_ok()
    }

    fn can_bootstrap_connection(&self, addr: &CustomAddr) -> bool {
        let state = self.0.state.borrow();
        wire::route_from_addr(addr, Some(state.service)).is_ok()
            && state.qualification.ready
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
        Poll::Ready(state.enqueue_datagram(target, transmit.contents))
    }
}

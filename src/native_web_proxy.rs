//! On-demand per-session localhost HTTP/WebSocket proxy for remote intranet Web services.
//!
//! Each session binds an ephemeral `127.0.0.1:0` loopback listener gated by a one-time
//! 128-bit bootstrap token exchanged for an `HttpOnly; SameSite=Lax` session cookie.
//! Zero WebView is used: system browsers talk directly to the loopback proxy, which
//! streams HTTP/1.1 and WebSocket frames over the authenticated MioCube Web service.

use std::{
    collections::{BTreeMap, BTreeSet},
    convert::Infallible,
    io,
    net::{Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use futures_util::{SinkExt as _, Stream, StreamExt as _};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::{
    BodyExt as _, Empty, Full, LengthLimitError, Limited, StreamBody, combinators::UnsyncBoxBody,
};
use hyper::{
    body::{Frame, Incoming},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use iroh::EndpointAddr;
use miocube_types::host_ipc::WebProxySessionDto;
use p2panda_core::{Hash, VerifyingKey};
use ring::{
    constant_time, digest,
    rand::{SecureRandom, SystemRandom},
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Notify,
    task::JoinSet,
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tokio_websockets::{CloseCode, Limits, Message, ServerBuilder};
use url::Url;

use crate::{
    native_client::{ClientError, NativeClientRuntime},
    native_web::WebProxySocketStream,
    service_policy::{self, Service, ServiceAccess},
    web::{self, ResponseEvent, WebRequest, WebSocketMessage},
};

/// Maximum concurrent on-demand loopback proxy sessions per `NativeClient`.
pub const MAX_SESSIONS: usize = 8;

/// Idle timeout after which an inactive loopback proxy session is automatically reclaimed.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

const SESSION_COOKIE_PREFIX: &str = "_miocube_proxy";
const AUTH_PATH: &str = "/_miocube_auth";
const WS_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const SESSION_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

type ProxyBody = UnsyncBoxBody<Bytes, io::Error>;

/// Drop guard that cancels all active proxy listeners when `NativeClientRuntime` drops.
pub(crate) struct WebProxyOwner(pub Arc<NativeWebProxy>);

impl Drop for WebProxyOwner {
    fn drop(&mut self) {
        self.0.cancel_all();
    }
}

#[derive(Default)]
struct ProxyState {
    sessions: BTreeMap<String, Arc<ProxySessionEntry>>,
    closed: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct PolicyBaseline {
    initial_disabled_decl_rev: Option<Hash>,
    initial_denied_rule_rev: Option<Hash>,
}

struct ProxySessionEntry {
    id: String,
    peer: VerifyingKey,
    #[allow(dead_code)]
    origin: String,
    #[allow(dead_code)]
    local_port: u16,
    cancel: CancellationToken,
    exited: AtomicBool,
    exit_notify: Notify,
    policy_baseline: Mutex<PolicyBaseline>,
}

impl ProxySessionEntry {
    fn mark_exited(&self) {
        self.exited.store(true, Ordering::Release);
        self.exit_notify.notify_waiters();
    }

    async fn wait_exited(&self) {
        let _ = tokio::time::timeout(SESSION_SHUTDOWN_TIMEOUT, async {
            loop {
                let notified = self.exit_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.exited.load(Ordering::Acquire) {
                    return;
                }
                notified.await;
            }
        })
        .await;
    }
}

struct SessionCtx {
    runtime: Weak<NativeClientRuntime>,
    peer_addr: EndpointAddr,
    target_origin: String,
    target_host: String,
    local_port: u16,
    bootstrap_token: Mutex<Option<String>>,
    session_cookie: String,
    cancel: CancellationToken,
    started: tokio::time::Instant,
    last_activity_ms: AtomicU64,
    active_requests: AtomicUsize,
    ws_tasks: TaskTracker,
}

impl SessionCtx {
    fn touch(&self) {
        let elapsed = self.started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        self.last_activity_ms.store(elapsed, Ordering::Relaxed);
    }

    fn begin_request(self: &Arc<Self>) -> ActiveRequestGuard {
        self.touch();
        self.active_requests.fetch_add(1, Ordering::AcqRel);
        ActiveRequestGuard {
            ctx: Arc::clone(self),
        }
    }

    fn is_idle(&self, idle_timeout: Duration) -> bool {
        if self.active_requests.load(Ordering::Acquire) > 0 {
            return false;
        }
        let last = Duration::from_millis(self.last_activity_ms.load(Ordering::Relaxed));
        self.started.elapsed().saturating_sub(last) >= idle_timeout
    }

    fn idle_deadline(&self, idle_timeout: Duration) -> tokio::time::Instant {
        if self.active_requests.load(Ordering::Acquire) > 0 {
            return tokio::time::Instant::now() + idle_timeout.min(Duration::from_secs(5));
        }
        let last = Duration::from_millis(self.last_activity_ms.load(Ordering::Relaxed));
        self.started + last + idle_timeout
    }
}

struct ActiveRequestGuard {
    ctx: Arc<SessionCtx>,
}

impl ActiveRequestGuard {
    fn touch(&self) {
        self.ctx.touch();
    }
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        self.ctx.touch();
        self.ctx.active_requests.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Manages up to [`MAX_SESSIONS`] on-demand `127.0.0.1:0` loopback HTTP/WebSocket proxies.
pub struct NativeWebProxy {
    state: Mutex<ProxyState>,
    tasks: tokio::sync::Mutex<JoinSet<()>>,
    idle_timeout: Duration,
}

impl NativeWebProxy {
    pub fn new() -> Arc<Self> {
        Self::with_idle_timeout(IDLE_TIMEOUT)
    }

    pub(crate) fn with_idle_timeout(idle_timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ProxyState::default()),
            tasks: tokio::sync::Mutex::new(JoinSet::new()),
            idle_timeout,
        })
    }

    /// Open a new ephemeral loopback HTTP/WebSocket proxy session bound to `target_url`'s origin.
    pub(crate) async fn open_session(
        self: &Arc<Self>,
        runtime: Weak<NativeClientRuntime>,
        peer_addr: EndpointAddr,
        peer: VerifyingKey,
        target_url: &str,
        access: &ServiceAccess,
    ) -> Result<WebProxySessionDto, ClientError> {
        let parsed = parse_target_url(target_url)?;
        {
            let state = self.state.lock().unwrap();
            if state.closed {
                return Err("Web proxy is closed".into());
            }
            if state.sessions.len() >= MAX_SESSIONS {
                return Err("Web proxy session limit reached".into());
            }
        }

        let bootstrap_token = random_hex_128()?;
        let session_cookie = random_hex_128()?;
        let id = format!("wp-{}", random_hex_128()?);

        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
        let local_port = listener.local_addr()?.port();

        let local_url = build_bootstrap_url(local_port, &bootstrap_token, &parsed.next)?;
        let baseline = snapshot_policy_baseline(access, peer);
        let cancel = CancellationToken::new();

        let entry = Arc::new(ProxySessionEntry {
            id: id.clone(),
            peer,
            origin: parsed.origin.clone(),
            local_port,
            cancel: cancel.clone(),
            exited: AtomicBool::new(false),
            exit_notify: Notify::new(),
            policy_baseline: Mutex::new(baseline),
        });

        let mut tasks = self.tasks.lock().await;
        while tasks.try_join_next().is_some() {}
        {
            let mut state = self.state.lock().unwrap();
            if state.closed {
                return Err("Web proxy is closed".into());
            }
            if state.sessions.len() >= MAX_SESSIONS {
                return Err("Web proxy session limit reached".into());
            }
            state.sessions.insert(id.clone(), Arc::clone(&entry));
        }

        let ctx = Arc::new(SessionCtx {
            runtime,
            peer_addr: peer_addr.clone(),
            target_origin: parsed.origin.clone(),
            target_host: parsed.host,
            local_port,
            bootstrap_token: Mutex::new(Some(bootstrap_token)),
            session_cookie,
            cancel: cancel.clone(),
            started: tokio::time::Instant::now(),
            last_activity_ms: AtomicU64::new(0),
            active_requests: AtomicUsize::new(0),
            ws_tasks: TaskTracker::new(),
        });

        let proxy = Arc::clone(self);
        let idle_timeout = self.idle_timeout;
        tasks.spawn(async move {
            run_session_listener(proxy, entry, ctx, listener, idle_timeout).await;
        });

        Ok(WebProxySessionDto {
            id,
            peer: peer_addr.id.to_string(),
            origin: parsed.origin,
            local_url,
        })
    }

    /// Close a single proxy session by ID and wait until its loopback listener has stopped.
    pub async fn close_session(&self, id: &str) -> bool {
        let entry = self.state.lock().unwrap().sessions.remove(id);
        let Some(entry) = entry else {
            return false;
        };
        entry.cancel.cancel();
        entry.wait_exited().await;
        true
    }

    /// Synchronously cancel and remove all proxy sessions targeting `peer`.
    pub fn close_peer(&self, peer: VerifyingKey) -> usize {
        let removed: Vec<Arc<ProxySessionEntry>> = {
            let mut state = self.state.lock().unwrap();
            let ids: Vec<String> = state
                .sessions
                .iter()
                .filter_map(|(id, entry)| (entry.peer == peer).then(|| id.clone()))
                .collect();
            ids.into_iter()
                .filter_map(|id| state.sessions.remove(&id))
                .collect()
        };
        let count = removed.len();
        for entry in removed {
            entry.cancel.cancel();
        }
        count
    }

    /// Enforce updated membership / Web service ACL / provider declaration state on all sessions.
    pub(crate) fn enforce_access(&self, access: &ServiceAccess) {
        let now = service_policy::now();
        let revoked: Vec<Arc<ProxySessionEntry>> = {
            let mut state = self.state.lock().unwrap();
            let mut to_remove = Vec::new();
            for (id, entry) in &state.sessions {
                if should_revoke_session(entry, access, now) {
                    to_remove.push(id.clone());
                }
            }
            to_remove
                .into_iter()
                .filter_map(|id| state.sessions.remove(&id))
                .collect()
        };
        for entry in revoked {
            entry.cancel.cancel();
        }
    }

    /// Synchronously cancel all active proxy sessions (used by Drop guards).
    pub fn cancel_all(&self) {
        let entries: Vec<Arc<ProxySessionEntry>> = {
            let mut state = self.state.lock().unwrap();
            state.closed = true;
            std::mem::take(&mut state.sessions).into_values().collect()
        };
        for entry in entries {
            entry.cancel.cancel();
        }
    }

    /// Close all active proxy sessions, wait for listeners and in-flight streams to stop.
    pub async fn close_all(&self) {
        let entries: Vec<Arc<ProxySessionEntry>> = {
            let mut state = self.state.lock().unwrap();
            state.closed = true;
            std::mem::take(&mut state.sessions).into_values().collect()
        };
        for entry in &entries {
            entry.cancel.cancel();
        }
        for entry in &entries {
            entry.wait_exited().await;
        }
        let mut tasks = self.tasks.lock().await;
        while tasks.join_next().await.is_some() {}
    }

    /// Number of currently registered proxy sessions.
    pub fn active_session_count(&self) -> usize {
        self.state.lock().unwrap().sessions.len()
    }
}

fn snapshot_policy_baseline(access: &ServiceAccess, peer: VerifyingKey) -> PolicyBaseline {
    let now = service_policy::now();
    let initial_disabled_decl_rev = access
        .ledger
        .declaration(peer, Service::Web)
        .filter(|decl| !decl.enabled)
        .map(|decl| decl.revision);
    let rule = access.ledger.rule(peer, Service::Web);
    let allowed = access
        .ledger
        .allows(peer, Service::Web, access.local, &access.auth, now);
    let initial_denied_rule_rev = if allowed { None } else { rule.revision };
    PolicyBaseline {
        initial_disabled_decl_rev,
        initial_denied_rule_rev,
    }
}

fn should_revoke_session(entry: &ProxySessionEntry, access: &ServiceAccess, now: u64) -> bool {
    if !web::peer_permitted(access, entry.peer) {
        return true;
    }
    let mut baseline = entry.policy_baseline.lock().unwrap();
    if let Some(decl) = access.ledger.declaration(entry.peer, Service::Web) {
        if decl.enabled {
            baseline.initial_disabled_decl_rev = None;
        } else if Some(decl.revision) != baseline.initial_disabled_decl_rev {
            return true;
        }
    }
    let allowed = access
        .ledger
        .allows(entry.peer, Service::Web, access.local, &access.auth, now);
    if allowed {
        baseline.initial_denied_rule_rev = None;
    } else {
        let rule = access.ledger.rule(entry.peer, Service::Web);
        if rule.revision.is_some() && rule.revision != baseline.initial_denied_rule_rev {
            return true;
        }
    }
    false
}

async fn run_session_listener(
    proxy: Arc<NativeWebProxy>,
    entry: Arc<ProxySessionEntry>,
    ctx: Arc<SessionCtx>,
    listener: TcpListener,
    idle_timeout: Duration,
) {
    let session_cancel = ctx.cancel.clone();
    let mut connections = JoinSet::new();

    loop {
        if ctx.is_idle(idle_timeout) {
            break;
        }
        let deadline = ctx.idle_deadline(idle_timeout);
        tokio::select! {
            biased;
            _ = session_cancel.cancelled() => break,
            _ = tokio::time::sleep_until(deadline) => {
                if ctx.is_idle(idle_timeout) {
                    break;
                }
            }
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { break };
                let _ = stream.set_nodelay(true);
                let conn_ctx = Arc::clone(&ctx);
                let conn_cancel = session_cancel.child_token();
                connections.spawn(async move {
                    serve_connection(stream, conn_ctx, conn_cancel).await;
                });
            }
            _ = connections.join_next(), if !connections.is_empty() => {}
        }
    }

    // Drop the listener first so the loopback port is released immediately.
    drop(listener);
    session_cancel.cancel();

    {
        let mut state = proxy.state.lock().unwrap();
        if state
            .sessions
            .get(&entry.id)
            .is_some_and(|existing| Arc::ptr_eq(existing, &entry))
        {
            state.sessions.remove(&entry.id);
        }
    }

    ctx.ws_tasks.close();
    let drained = tokio::time::timeout(SESSION_SHUTDOWN_TIMEOUT, async {
        while connections.join_next().await.is_some() {}
        ctx.ws_tasks.wait().await;
    })
    .await;
    if drained.is_err() {
        connections.abort_all();
        while connections.join_next().await.is_some() {}
    }

    entry.mark_exited();
}

async fn serve_connection(stream: TcpStream, ctx: Arc<SessionCtx>, conn_cancel: CancellationToken) {
    let io = TokioIo::new(stream);
    let service = service_fn(move |req: Request<Incoming>| {
        let ctx = Arc::clone(&ctx);
        async move { Ok::<Response<ProxyBody>, Infallible>(handle_request(req, ctx).await) }
    });
    let conn = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(30))
        .keep_alive(true)
        .serve_connection(io, service)
        .with_upgrades();

    tokio::select! {
        biased;
        _ = conn_cancel.cancelled() => {}
        result = conn => {
            let _ = result;
        }
    }
}

async fn handle_request(req: Request<Incoming>, ctx: Arc<SessionCtx>) -> Response<ProxyBody> {
    if ctx.cancel.is_cancelled() {
        return text_response(StatusCode::SERVICE_UNAVAILABLE, "Web proxy session closed");
    }
    let active = ctx.begin_request();

    if req.uri().path() == AUTH_PATH {
        return handle_bootstrap_auth(&req, &ctx);
    }

    let (authenticated, upstream_cookie) =
        extract_and_strip_proxy_cookie(req.headers(), ctx.local_port, &ctx.session_cookie);
    if !authenticated {
        return forbidden_response();
    }

    if !validate_request_origin(req.method(), req.headers(), ctx.local_port) {
        return forbidden_response();
    }

    if req.method() == Method::CONNECT {
        return text_response(
            StatusCode::METHOD_NOT_ALLOWED,
            "CONNECT is not allowed on Web proxy",
        );
    }

    if is_websocket_upgrade(&req) {
        return handle_websocket_upgrade(req, ctx, upstream_cookie, active).await;
    }

    handle_http_proxy(req, ctx, upstream_cookie, active).await
}

fn handle_bootstrap_auth(req: &Request<Incoming>, ctx: &SessionCtx) -> Response<ProxyBody> {
    if req.method() != Method::GET {
        return forbidden_response();
    }
    let uri_str = req.uri().to_string();
    let Ok(parsed) = Url::parse(&format!("http://127.0.0.1{uri_str}")) else {
        return text_response(StatusCode::BAD_REQUEST, "invalid auth URL");
    };

    let mut token: Option<String> = None;
    let mut next_param: Option<String> = None;
    for (k, v) in parsed.query_pairs() {
        if k == "t" && token.is_none() {
            token = Some(v.into_owned());
        } else if k == "next" && next_param.is_none() {
            next_param = Some(v.into_owned());
        }
    }

    let Some(provided) = token else {
        return forbidden_response();
    };
    let next = match next_param.as_deref() {
        None | Some("") => "/".to_owned(),
        Some(raw) => match validate_relative_next(raw) {
            Some(valid) => valid,
            None => return text_response(StatusCode::BAD_REQUEST, "invalid redirect target"),
        },
    };

    {
        let mut slot = ctx.bootstrap_token.lock().unwrap();
        let matched = slot.as_deref().is_some_and(|expected| {
            constant_time::verify_slices_are_equal(provided.as_bytes(), expected.as_bytes()).is_ok()
        });
        if !matched {
            return forbidden_response();
        }
        // Strictly one-time consumption.
        *slot = None;
    }

    let cookie_name = session_cookie_name(ctx.local_port);
    let cookie_value = format!(
        "{cookie_name}={}; Path=/; HttpOnly; SameSite=Lax",
        ctx.session_cookie
    );
    Response::builder()
        .status(StatusCode::FOUND)
        .header(header::LOCATION, next)
        .header(header::SET_COOKIE, cookie_value)
        .header(header::CACHE_CONTROL, "no-store")
        .body(empty_body())
        .unwrap_or_else(|_| text_response(StatusCode::INTERNAL_SERVER_ERROR, "response error"))
}

async fn handle_http_proxy(
    req: Request<Incoming>,
    ctx: Arc<SessionCtx>,
    upstream_cookie: Option<String>,
    active: ActiveRequestGuard,
) -> Response<ProxyBody> {
    let Some(runtime) = ctx.runtime.upgrade() else {
        return text_response(StatusCode::BAD_GATEWAY, "MioCube client closed");
    };

    let Some(upstream_url) = build_upstream_http_url(&ctx.target_origin, req.uri()) else {
        return text_response(StatusCode::BAD_REQUEST, "invalid request target");
    };

    if let Some(cl) = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<usize>().ok())
        && cl > web::MAX_REQUEST_BODY
    {
        return text_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body exceeds 1 MiB limit",
        );
    }

    let method = req.method().as_str().to_owned();
    let headers = collect_request_headers(
        req.headers(),
        upstream_cookie,
        ctx.local_port,
        &ctx.target_origin,
        false,
    );

    let limited = Limited::new(req.into_body(), web::MAX_REQUEST_BODY);
    let body = match limited.collect().await {
        Ok(collected) => collected.to_bytes().to_vec(),
        Err(err) => {
            if err.downcast_ref::<LengthLimitError>().is_some() {
                return text_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "request body exceeds 1 MiB limit",
                );
            }
            return text_response(StatusCode::BAD_REQUEST, "failed to read request body");
        }
    };

    let web_request = WebRequest {
        url: upstream_url,
        method,
        headers,
        body,
    };

    let mut stream = match tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => Err("Web proxy session closed".into()),
        res = runtime.open_web_proxy_response(ctx.peer_addr.clone(), web_request) => res,
    } {
        Ok(stream) => stream,
        Err(_) => return text_response(StatusCode::BAD_GATEWAY, "upstream web request failed"),
    };

    // Drop strong runtime reference immediately once the stream is open.
    drop(runtime);

    let head = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => {
            return text_response(StatusCode::SERVICE_UNAVAILABLE, "Web proxy session closed");
        }
        event = stream.rx.recv() => match event {
            Some(ResponseEvent::Head { response }) => response,
            _ => return text_response(StatusCode::BAD_GATEWAY, "upstream web response failed"),
        }
    };

    let Ok(status) = StatusCode::from_u16(head.status) else {
        return text_response(StatusCode::BAD_GATEWAY, "invalid upstream HTTP status");
    };

    let mut builder = Response::builder().status(status);
    let nominated = connection_nominated_headers(
        head.headers
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_str())),
    );
    for (name, value) in &head.headers {
        if !should_forward_http_header(name, &nominated) {
            continue;
        }
        if name.eq_ignore_ascii_case("location") {
            let rewritten = rewrite_location_header(
                value,
                &head.url,
                &ctx.target_origin,
                ctx.local_port,
            );
            if let Ok(hv) = HeaderValue::from_str(&rewritten) {
                builder = builder.header(header::LOCATION, hv);
            }
            continue;
        }
        if name.eq_ignore_ascii_case("set-cookie") {
            if let Some(rewritten) = rewrite_set_cookie_header(value, &ctx.target_host)
                && let Ok(hv) = HeaderValue::from_str(&rewritten)
            {
                builder = builder.header(header::SET_COOKIE, hv);
            }
            continue;
        }
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            builder = builder.header(hn, hv);
        }
    }

    let body_stream = ProxyResponseStream {
        rx: stream.rx,
        cancel: Some(stream.cancel),
        active,
        finished: false,
    };
    let body = StreamBody::new(body_stream).boxed_unsync();
    builder
        .body(body)
        .unwrap_or_else(|_| text_response(StatusCode::BAD_GATEWAY, "invalid upstream headers"))
}

struct ProxyResponseStream {
    rx: tokio::sync::mpsc::Receiver<ResponseEvent>,
    cancel: Option<tokio_util::sync::DropGuard>,
    active: ActiveRequestGuard,
    finished: bool,
}

impl Stream for ProxyResponseStream {
    type Item = Result<Frame<Bytes>, io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.finished {
            return Poll::Ready(None);
        }
        loop {
            match self.rx.poll_recv(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(ResponseEvent::Chunk { body })) => {
                    self.active.touch();
                    if body.is_empty() {
                        continue;
                    }
                    return Poll::Ready(Some(Ok(Frame::data(Bytes::from(body)))));
                }
                Poll::Ready(Some(ResponseEvent::Finished)) => {
                    self.finished = true;
                    // Stream completed cleanly; disarm cancellation so provider receipt finishes.
                    if let Some(guard) = self.cancel.take() {
                        guard.disarm();
                    }
                    return Poll::Ready(None);
                }
                Poll::Ready(Some(ResponseEvent::Failed)) | Poll::Ready(None) => {
                    self.finished = true;
                    return Poll::Ready(Some(Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "upstream web response terminated unexpectedly",
                    ))));
                }
                Poll::Ready(Some(ResponseEvent::Head { .. })) => continue,
            }
        }
    }
}

async fn handle_websocket_upgrade(
    req: Request<Incoming>,
    ctx: Arc<SessionCtx>,
    upstream_cookie: Option<String>,
    active: ActiveRequestGuard,
) -> Response<ProxyBody> {
    let Some(ws_key) = req
        .headers()
        .get(header::SEC_WEBSOCKET_KEY)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
    else {
        return text_response(StatusCode::BAD_REQUEST, "missing Sec-WebSocket-Key");
    };

    let Some(ws_url) = build_upstream_ws_url(&ctx.target_origin, req.uri()) else {
        return text_response(StatusCode::BAD_REQUEST, "invalid WebSocket target");
    };

    let ws_headers = collect_request_headers(
        req.headers(),
        upstream_cookie,
        ctx.local_port,
        &ctx.target_origin,
        true,
    );

    let Some(runtime) = ctx.runtime.upgrade() else {
        return text_response(StatusCode::BAD_GATEWAY, "MioCube client closed");
    };

    let upstream = match tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => Err("Web proxy session closed".into()),
        res = runtime.open_web_proxy_socket(ctx.peer_addr.clone(), ws_url, ws_headers) => res,
    } {
        Ok(socket) => socket,
        Err(_) => return text_response(StatusCode::BAD_GATEWAY, "upstream WebSocket failed"),
    };

    // Release strong runtime reference immediately.
    drop(runtime);

    let accept_key = compute_ws_accept(&ws_key);
    let mut builder = Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::UPGRADE, "websocket")
        .header(header::CONNECTION, "Upgrade")
        .header(header::SEC_WEBSOCKET_ACCEPT, accept_key);

    for (name, value) in &upstream.headers {
        if name.eq_ignore_ascii_case("sec-websocket-protocol")
            && let Ok(hv) = HeaderValue::from_str(value)
        {
            builder = builder.header(header::SEC_WEBSOCKET_PROTOCOL, hv);
        }
    }

    let on_upgrade = hyper::upgrade::on(req);
    let session_cancel = ctx.cancel.clone();
    let ws_ctx = Arc::clone(&ctx);
    ctx.ws_tasks.spawn(async move {
        let _active = active;
        bridge_websocket(on_upgrade, upstream, session_cancel, ws_ctx).await;
    });

    builder
        .body(empty_body())
        .unwrap_or_else(|_| text_response(StatusCode::INTERNAL_SERVER_ERROR, "upgrade error"))
}

async fn bridge_websocket(
    on_upgrade: hyper::upgrade::OnUpgrade,
    mut upstream: WebProxySocketStream,
    session_cancel: CancellationToken,
    ctx: Arc<SessionCtx>,
) {
    let upgraded = tokio::select! {
        biased;
        _ = session_cancel.cancelled() => {
            upstream.close().await;
            return;
        }
        result = on_upgrade => match result {
            Ok(upgraded) => upgraded,
            Err(_) => {
                upstream.close().await;
                return;
            }
        }
    };

    let ws_stream = ServerBuilder::new()
        .limits(Limits::default().max_payload_len(Some(web::MAX_SOCKET_MESSAGE)))
        .serve(TokioIo::new(upgraded));
    let (mut client_sink, mut client_stream) = ws_stream.split();

    let mut browser_closed = false;
    let mut upstream_closed = false;

    loop {
        tokio::select! {
            biased;
            _ = session_cancel.cancelled() => break,
            browser_item = client_stream.next() => {
                match browser_item {
                    Some(Ok(msg)) => {
                        ctx.touch();
                        if msg.is_ping() {
                            // tokio-websockets queues Pong automatically; flush so it leaves immediately.
                            let _ = client_sink.flush().await;
                            continue;
                        }
                        if msg.is_pong() {
                            continue;
                        }
                        let Some(ws_msg) = browser_to_upstream_message(&msg) else {
                            continue;
                        };
                        let is_close = ws_msg.is_close();
                        if ws_msg.validate().is_err() {
                            break;
                        }
                        if upstream.outgoing.send(ws_msg).await.is_err() {
                            upstream_closed = true;
                            break;
                        }
                        if is_close {
                            browser_closed = true;
                            break;
                        }
                    }
                    Some(Err(_)) | None => {
                        browser_closed = true;
                        break;
                    }
                }
            }
            remote_item = upstream.incoming.recv() => {
                match remote_item {
                    Some(ws_msg) => {
                        ctx.touch();
                        let is_close = ws_msg.is_close();
                        let msg = upstream_to_browser_message(ws_msg);
                        if client_sink.send(msg).await.is_err() {
                            browser_closed = true;
                            break;
                        }
                        if is_close {
                            upstream_closed = true;
                            break;
                        }
                    }
                    None => {
                        upstream_closed = true;
                        break;
                    }
                }
            }
        }
    }

    if !browser_closed {
        let _ = tokio::time::timeout(
            Duration::from_millis(500),
            client_sink.send(Message::close(Some(CloseCode::NORMAL_CLOSURE), "")),
        )
        .await;
    }
    let _ = tokio::time::timeout(Duration::from_millis(500), client_sink.close()).await;

    if session_cancel.is_cancelled() {
        upstream.cancel.cancel();
    }
    let _ = upstream_closed;
    upstream.close().await;
}

fn browser_to_upstream_message(msg: &Message) -> Option<WebSocketMessage> {
    if let Some(text) = msg.as_text() {
        Some(WebSocketMessage::Text {
            text: text.to_owned(),
        })
    } else if msg.is_binary() {
        Some(WebSocketMessage::Binary {
            data: msg.as_payload().to_vec(),
        })
    } else if let Some((code, reason)) = msg.as_close() {
        let (safe_code, safe_reason) = if code.is_reserved() || reason.len() > 123 {
            (1000u16, String::new())
        } else {
            (u16::from(code), reason.to_owned())
        };
        Some(WebSocketMessage::Close {
            code: safe_code,
            reason: safe_reason,
        })
    } else {
        None
    }
}

fn upstream_to_browser_message(msg: WebSocketMessage) -> Message {
    match msg {
        WebSocketMessage::Text { text } => Message::text(text),
        WebSocketMessage::Binary { data } => Message::binary(data),
        WebSocketMessage::Close { code, reason } => {
            if let Ok(close_code) = CloseCode::try_from(code)
                && !close_code.is_reserved()
                && reason.len() <= 123
            {
                Message::close(Some(close_code), &reason)
            } else {
                Message::close(Some(CloseCode::NORMAL_CLOSURE), "")
            }
        }
    }
}

struct ParsedTarget {
    origin: String,
    host: String,
    next: String,
}

fn parse_target_url(target_url: &str) -> Result<ParsedTarget, ClientError> {
    let url = Url::parse(target_url)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("Web proxy requires an HTTP(S) URL without user information".into());
    }
    let origin = url.origin().ascii_serialization();
    let host = url
        .host_str()
        .ok_or("Web proxy target missing host")?
        .to_ascii_lowercase();
    let mut raw_next = url.path().to_owned();
    if raw_next.is_empty() {
        raw_next.push('/');
    }
    if let Some(query) = url.query() {
        raw_next.push('?');
        raw_next.push_str(query);
    }
    let next = validate_relative_next(&raw_next)
        .ok_or("Web proxy target path is not a safe relative path")?;
    Ok(ParsedTarget { origin, host, next })
}

fn validate_relative_next(raw: &str) -> Option<String> {
    if !raw.starts_with('/') || raw.starts_with("//") || raw.starts_with("/\\") {
        return None;
    }
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let check = Url::parse(&format!("http://127.0.0.1{raw}")).ok()?;
    if check.host_str() != Some("127.0.0.1")
        || !check.username().is_empty()
        || check.password().is_some()
    {
        return None;
    }
    let mut safe = check.path().to_owned();
    if safe.is_empty() {
        safe.push('/');
    }
    if let Some(query) = check.query() {
        safe.push('?');
        safe.push_str(query);
    }
    if !safe.starts_with('/') || safe.starts_with("//") || HeaderValue::from_str(&safe).is_err() {
        return None;
    }
    Some(safe)
}

fn build_bootstrap_url(
    port: u16,
    bootstrap_token: &str,
    next: &str,
) -> Result<String, ClientError> {
    let mut local = Url::parse(&format!("http://127.0.0.1:{port}{AUTH_PATH}"))?;
    local
        .query_pairs_mut()
        .append_pair("t", bootstrap_token)
        .append_pair("next", next);
    Ok(local.to_string())
}

fn random_hex_128() -> Result<String, ClientError> {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 16];
    rng.fill(&mut bytes)
        .map_err(|_| "failed to generate Web proxy random token")?;
    Ok(hex::encode(bytes))
}

fn session_cookie_name(local_port: u16) -> String {
    format!("{SESSION_COOKIE_PREFIX}_{local_port}")
}

fn is_proxy_cookie_name(name: &str) -> bool {
    name.get(..SESSION_COOKIE_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(SESSION_COOKIE_PREFIX))
}

fn extract_and_strip_proxy_cookie(
    headers: &HeaderMap,
    local_port: u16,
    expected_cookie: &str,
) -> (bool, Option<String>) {
    let expected_name = session_cookie_name(local_port);
    let mut matched = false;
    let mut mismatched = false;
    let mut forwarded = Vec::new();

    for value in headers.get_all(header::COOKIE) {
        let Ok(raw) = value.to_str() else {
            return (false, None);
        };
        for segment in raw.split(';') {
            let trimmed = segment.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((name, val)) = trimmed.split_once('=') {
                let cookie_name = name.trim();
                if cookie_name == expected_name {
                    if constant_time::verify_slices_are_equal(
                        val.trim().as_bytes(),
                        expected_cookie.as_bytes(),
                    )
                    .is_ok()
                    {
                        matched = true;
                    } else {
                        mismatched = true;
                    }
                    continue;
                }
                if is_proxy_cookie_name(cookie_name) {
                    // Never leak sibling port-scoped or legacy proxy cookies upstream.
                    continue;
                }
            }
            forwarded.push(trimmed);
        }
    }

    let authenticated = matched && !mismatched;
    let upstream_cookie = (!forwarded.is_empty()).then(|| forwarded.join("; "));
    (authenticated, upstream_cookie)
}

fn validate_request_origin(method: &Method, headers: &HeaderMap, local_port: u16) -> bool {
    let expected_origin = format!("http://127.0.0.1:{local_port}");
    let mut origins = headers.get_all(header::ORIGIN).iter();
    if let Some(first) = origins.next() {
        if origins.next().is_some() {
            return false;
        }
        let Ok(origin_str) = first.to_str() else {
            return false;
        };
        if origin_str != expected_origin {
            return false;
        }
    }

    if method != Method::GET && method != Method::HEAD {
        for value in headers.get_all("sec-fetch-site") {
            let Ok(site) = value.to_str() else {
                return false;
            };
            if site.trim().eq_ignore_ascii_case("cross-site") {
                return false;
            }
        }
    }

    true
}

fn is_websocket_upgrade(req: &Request<Incoming>) -> bool {
    if req.method() != Method::GET {
        return false;
    }
    let has_ws_upgrade = req
        .headers()
        .get_all(header::UPGRADE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| {
            v.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("websocket"))
        });
    let has_conn_upgrade = req
        .headers()
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| {
            v.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
        });
    let has_version_13 = req
        .headers()
        .get(header::SEC_WEBSOCKET_VERSION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == "13");
    has_ws_upgrade
        && has_conn_upgrade
        && has_version_13
        && req.headers().contains_key(header::SEC_WEBSOCKET_KEY)
}

fn compute_ws_accept(key: &str) -> String {
    let mut combined = Vec::with_capacity(key.len() + WS_GUID.len());
    combined.extend_from_slice(key.as_bytes());
    combined.extend_from_slice(WS_GUID);
    let hash = digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, &combined);
    STANDARD.encode(hash.as_ref())
}

fn build_upstream_http_url(target_origin: &str, uri: &http::Uri) -> Option<String> {
    let pq = uri.path_and_query().map_or("/", |pq| pq.as_str());
    if !pq.starts_with('/') {
        return None;
    }
    let candidate = format!("{target_origin}{pq}");
    let parsed = Url::parse(&candidate).ok()?;
    if parsed.origin().ascii_serialization() != target_origin
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    Some(parsed.to_string())
}

fn build_upstream_ws_url(target_origin: &str, uri: &http::Uri) -> Option<String> {
    let http_url = build_upstream_http_url(target_origin, uri)?;
    let mut parsed = Url::parse(&http_url).ok()?;
    let ws_scheme = match parsed.scheme() {
        "http" => "ws",
        "https" => "wss",
        _ => return None,
    };
    parsed.set_scheme(ws_scheme).ok()?;
    Some(parsed.to_string())
}

fn connection_nominated_headers<'a>(
    headers: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> BTreeSet<String> {
    let mut nominated = BTreeSet::new();
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("connection") {
            for token in value.split(',') {
                let token = token.trim();
                if !token.is_empty() {
                    nominated.insert(token.to_ascii_lowercase());
                }
            }
        }
    }
    nominated
}

fn is_hop_by_hop(name_lower: &str) -> bool {
    name_lower.starts_with("proxy-")
        || matches!(
            name_lower,
            "connection"
                | "keep-alive"
                | "transfer-encoding"
                | "te"
                | "trailer"
                | "upgrade"
                | "host"
                | "content-length"
        )
}

fn should_forward_http_header(name: &str, nominated: &BTreeSet<String>) -> bool {
    let lower = name.to_ascii_lowercase();
    !is_hop_by_hop(&lower) && !nominated.contains(&lower)
}

fn collect_request_headers(
    headers: &HeaderMap,
    upstream_cookie: Option<String>,
    local_port: u16,
    target_origin: &str,
    websocket: bool,
) -> Vec<(String, String)> {
    let nominated = connection_nominated_headers(
        headers
            .iter()
            .filter_map(|(name, value)| value.to_str().ok().map(|v| (name.as_str(), v))),
    );
    let local_origin = format!("http://127.0.0.1:{local_port}");
    let local_prefix = format!("{local_origin}/");

    let mut out = Vec::new();
    for (name, value) in headers {
        let name_str = name.as_str();
        let lower = name_str.to_ascii_lowercase();
        if lower == "cookie" {
            continue;
        }
        if !should_forward_http_header(name_str, &nominated) {
            continue;
        }
        if websocket
            && matches!(
                lower.as_str(),
                "sec-websocket-key" | "sec-websocket-version" | "sec-websocket-extensions"
            )
        {
            continue;
        }
        let Ok(val_str) = value.to_str() else {
            continue;
        };
        if lower == "origin" && val_str.eq_ignore_ascii_case(&local_origin) {
            out.push((name_str.to_owned(), target_origin.to_owned()));
        } else if lower == "referer" && val_str.starts_with(&local_prefix) {
            let suffix = &val_str[local_origin.len()..];
            out.push((name_str.to_owned(), format!("{target_origin}{suffix}")));
        } else {
            out.push((name_str.to_owned(), val_str.to_owned()));
        }
    }
    if let Some(cookie) = upstream_cookie {
        out.push(("cookie".to_owned(), cookie));
    }
    out
}

fn rewrite_location_header(
    location: &str,
    response_url: &str,
    target_origin: &str,
    local_port: u16,
) -> String {
    let trimmed = location.trim();
    if trimmed.is_empty() {
        return location.to_owned();
    }
    // Plain relative path (not protocol-relative `//...`) already stays on the proxy origin.
    if trimmed.starts_with('/') && !trimmed.starts_with("//") {
        return trimmed.to_owned();
    }
    let base = Url::parse(response_url)
        .or_else(|_| Url::parse(target_origin))
        .ok();
    let resolved = match base {
        Some(base) => base.join(trimmed).ok(),
        None => Url::parse(trimmed).ok(),
    };
    let Some(resolved) = resolved else {
        return trimmed.to_owned();
    };
    if resolved.origin().ascii_serialization() != target_origin {
        return trimmed.to_owned();
    }
    let mut relative = resolved.path().to_owned();
    if relative.is_empty() {
        relative.push('/');
    }
    if let Some(query) = resolved.query() {
        relative.push('?');
        relative.push_str(query);
    }
    if let Some(fragment) = resolved.fragment() {
        relative.push('#');
        relative.push_str(fragment);
    }
    if relative.starts_with("//") {
        format!("http://127.0.0.1:{local_port}{relative}")
    } else {
        relative
    }
}

fn rewrite_set_cookie_header(raw: &str, target_host: &str) -> Option<String> {
    let mut parts = raw.split(';');
    let first = parts.next()?.trim();
    if first.is_empty() {
        return None;
    }
    if let Some((cookie_name, _)) = first.split_once('=')
        && is_proxy_cookie_name(cookie_name.trim())
    {
        // Never allow upstream to set or overwrite any proxy authentication cookie.
        return None;
    }

    let mut out = vec![first.to_owned()];
    for attr in parts {
        let trimmed = attr.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.eq_ignore_ascii_case("secure") {
            // Strip Secure so loopback http://127.0.0.1:<port> clients return upstream cookies.
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=')
            && k.trim().eq_ignore_ascii_case("domain")
            && cookie_domain_matches_host(v.trim(), target_host)
        {
            continue;
        }
        out.push(trimmed.to_owned());
    }
    Some(out.join("; "))
}

fn cookie_domain_matches_host(domain: &str, target_host: &str) -> bool {
    let d = domain.trim_start_matches('.').to_ascii_lowercase();
    let h = target_host.trim_matches(['[', ']']).to_ascii_lowercase();
    if d.is_empty() || h.is_empty() {
        return false;
    }
    h == d || h.ends_with(&format!(".{d}"))
}

fn empty_body() -> ProxyBody {
    Empty::new()
        .map_err(|never| match never {})
        .boxed_unsync()
}

fn text_response(status: StatusCode, message: &'static str) -> Response<ProxyBody> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(
            Full::new(Bytes::from_static(message.as_bytes()))
                .map_err(|never| match never {})
                .boxed_unsync(),
        )
        .unwrap()
}

fn forbidden_response() -> Response<ProxyBody> {
    text_response(StatusCode::FORBIDDEN, "Forbidden")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_target_url_normalizes_origin_and_rejects_userinfo_or_bad_scheme() {
        let parsed = parse_target_url("http://127.0.0.1:3000/dashboard?tab=1").unwrap();
        assert_eq!(parsed.origin, "http://127.0.0.1:3000");
        assert_eq!(parsed.host, "127.0.0.1");
        assert_eq!(parsed.next, "/dashboard?tab=1");

        let root = parse_target_url("https://Intranet.Local:443").unwrap();
        assert_eq!(root.origin, "https://intranet.local");
        assert_eq!(root.next, "/");

        assert!(parse_target_url("http://user:pass@127.0.0.1:3000/").is_err());
        assert!(parse_target_url("ws://127.0.0.1:3000/").is_err());
        assert!(parse_target_url("file:///etc/passwd").is_err());
    }

    #[test]
    fn validate_relative_next_blocks_open_redirects_and_crlf() {
        assert_eq!(validate_relative_next("/").as_deref(), Some("/"));
        assert_eq!(
            validate_relative_next("/app/view?a=1&b=2").as_deref(),
            Some("/app/view?a=1&b=2")
        );
        assert!(validate_relative_next("//evil.example/phish").is_none());
        assert!(validate_relative_next("/\\evil.example").is_none());
        assert!(validate_relative_next("https://evil.example/").is_none());
        assert!(validate_relative_next("/ok\r\nX-Injected: 1").is_none());
    }

    #[test]
    fn cookie_extraction_verifies_proxy_cookie_and_preserves_upstream_cookies() {
        let port = 51234;
        let cookie_name = session_cookie_name(port);
        let expected = "0123456789abcdef0123456789abcdef";
        let mut headers = HeaderMap::new();
        headers.append(
            header::COOKIE,
            HeaderValue::from_str(&format!(
                "biz=1; {cookie_name}={expected}; _miocube_proxy_9999=sibling; _MIOCUBE_PROXY_8888=upper; _miocube_proxy=legacy; theme=dark"
            ))
            .unwrap(),
        );
        headers.append(header::COOKIE, HeaderValue::from_static("extra=ok"));

        let (auth, upstream) = extract_and_strip_proxy_cookie(&headers, port, expected);
        assert!(auth);
        assert_eq!(upstream.as_deref(), Some("biz=1; theme=dark; extra=ok"));

        // Mismatched duplicate proxy cookie for the same port must be rejected.
        headers.append(
            header::COOKIE,
            HeaderValue::from_str(&format!("{cookie_name}=deadbeef")).unwrap(),
        );
        let (auth_tossed, _) = extract_and_strip_proxy_cookie(&headers, port, expected);
        assert!(!auth_tossed);

        // Sibling port cookie alone must be rejected and stripped.
        let mut sibling_only = HeaderMap::new();
        sibling_only.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("biz=1; _miocube_proxy_9999={expected}")).unwrap(),
        );
        let (auth_sibling, upstream_sibling) =
            extract_and_strip_proxy_cookie(&sibling_only, port, expected);
        assert!(!auth_sibling);
        assert_eq!(upstream_sibling.as_deref(), Some("biz=1"));
    }

    #[test]
    fn request_origin_and_sec_fetch_site_validation() {
        let port = 51234;
        let empty = HeaderMap::new();
        assert!(validate_request_origin(&Method::GET, &empty, port));
        assert!(validate_request_origin(&Method::HEAD, &empty, port));
        assert!(validate_request_origin(&Method::POST, &empty, port));

        let mut same_origin = HeaderMap::new();
        same_origin.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:51234"),
        );
        assert!(validate_request_origin(&Method::GET, &same_origin, port));
        assert!(validate_request_origin(&Method::POST, &same_origin, port));

        // Duplicate Origin headers are rejected even if both match.
        let mut dup_origin = same_origin.clone();
        dup_origin.append(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:51234"),
        );
        assert!(!validate_request_origin(&Method::GET, &dup_origin, port));

        for bad in [
            "http://127.0.0.1:9999",
            "null",
            "http://localhost:51234",
            "https://127.0.0.1:51234",
        ] {
            let mut h = HeaderMap::new();
            h.insert(header::ORIGIN, HeaderValue::from_static(bad));
            assert!(!validate_request_origin(&Method::GET, &h, port));
            assert!(!validate_request_origin(&Method::POST, &h, port));
        }

        // Sec-Fetch-Site: cross-site is rejected for non-GET/HEAD, allowed for top-level GET/HEAD.
        let mut cross_site = HeaderMap::new();
        cross_site.insert(
            HeaderName::from_static("sec-fetch-site"),
            HeaderValue::from_static("Cross-Site"),
        );
        assert!(validate_request_origin(&Method::GET, &cross_site, port));
        assert!(validate_request_origin(&Method::HEAD, &cross_site, port));
        assert!(!validate_request_origin(&Method::POST, &cross_site, port));
        assert!(!validate_request_origin(&Method::DELETE, &cross_site, port));

        let mut same_site_post = same_origin;
        same_site_post.insert(
            HeaderName::from_static("sec-fetch-site"),
            HeaderValue::from_static("same-origin"),
        );
        assert!(validate_request_origin(&Method::POST, &same_site_post, port));
    }

    #[test]
    fn location_rewriting_keeps_same_origin_local_and_preserves_external() {
        assert_eq!(
            rewrite_location_header(
                "http://10.0.0.5:8080/login?next=%2F#top",
                "http://10.0.0.5:8080/",
                "http://10.0.0.5:8080",
                51234,
            ),
            "/login?next=%2F#top"
        );
        assert_eq!(
            rewrite_location_header(
                "//10.0.0.5:8080/app",
                "http://10.0.0.5:8080/",
                "http://10.0.0.5:8080",
                51234,
            ),
            "/app"
        );
        assert_eq!(
            rewrite_location_header(
                "http://10.0.0.5:8080//weird",
                "http://10.0.0.5:8080/",
                "http://10.0.0.5:8080",
                51234,
            ),
            "http://127.0.0.1:51234//weird"
        );
        assert_eq!(
            rewrite_location_header(
                "https://external.example/oauth",
                "http://10.0.0.5:8080/",
                "http://10.0.0.5:8080",
                51234,
            ),
            "https://external.example/oauth"
        );
    }

    #[test]
    fn set_cookie_rewriting_strips_matching_domain_secure_and_blocks_internal_name() {
        assert_eq!(
            rewrite_set_cookie_header(
                "sid=abc; Domain=.intranet.local; Path=/; HttpOnly; Secure",
                "app.intranet.local"
            )
            .as_deref(),
            Some("sid=abc; Path=/; HttpOnly")
        );
        assert_eq!(
            rewrite_set_cookie_header("sid=abc; Domain=other.example; Path=/", "app.intranet.local")
                .as_deref(),
            Some("sid=abc; Domain=other.example; Path=/")
        );
        assert!(
            rewrite_set_cookie_header("_miocube_proxy=hijack; Path=/", "127.0.0.1").is_none()
        );
        assert!(
            rewrite_set_cookie_header("_miocube_proxy_51234=hijack; Path=/", "127.0.0.1").is_none()
        );
        assert!(
            rewrite_set_cookie_header("_MIOCUBE_PROXY_9999=hijack; Path=/", "127.0.0.1").is_none()
        );
    }

    #[test]
    fn rfc6455_websocket_accept_vector() {
        assert_eq!(
            compute_ws_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }
}

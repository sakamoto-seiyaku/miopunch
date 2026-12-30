//! Provider-side HTTP(S), using the existing identity and single service ACL.
use crate::{
    data_stream::DataStream,
    native_client::{ClientError, NativeClient, NativeClientRuntime, allocate_service_handle},
    native_member_services::{MemberService, PeerDials, PeerStreamEnd, ServiceTransport},
    service_policy::{Service, ServiceAccess},
    web::{self, RequestHead, ResponseHead, WebRequest, WebResponse},
};
use iroh::EndpointAddr;
use p2panda_core::VerifyingKey;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

const MAX_FLOWS: usize = 16;
#[path = "native_web_socket.rs"]
mod socket;

struct Flow {
    peer: VerifyingKey,
    provider: bool,
    origin: Option<String>,
    connection: Option<ServiceTransport>,
    cancel: CancellationToken,
    phase: &'static str,
    completed: bool,
}
struct RequestSlot {
    cancel: CancellationToken,
    result: Mutex<Option<Result<WebResponse, String>>>,
    done: AtomicBool,
    joined: tokio::sync::Notify,
}
#[derive(Default)]
struct State {
    access: Option<Arc<ServiceAccess>>,
    origins: BTreeSet<String>,
    trust_roots_pem: Vec<String>,
    client: Option<reqwest::Client>,
    tls: Option<Arc<rustls::ClientConfig>>,
    sockets: BTreeMap<u64, Arc<socket::SocketSlot>>,
    requests: BTreeMap<u64, Arc<RequestSlot>>,
    responses: BTreeMap<u64, Arc<web::ResponseSlot>>,
    flows: BTreeMap<u64, Flow>,
    #[cfg(not(target_arch = "wasm32"))]
    proxy: Option<std::sync::Weak<crate::native_web_proxy::NativeWebProxy>>,
    closed: bool,
    completed: u64,
    failed: u64,
    last_failure_phase: Option<&'static str>,
}
pub(crate) struct NativeWeb {
    handles: Arc<std::sync::atomic::AtomicU64>,
    state: Mutex<State>,
    gate: crate::admission_gate::AdmissionGate,
    tasks: tokio::sync::Mutex<JoinSet<()>>,
    connecting: PeerDials,
    joined: tokio::sync::Notify,
}
pub(crate) struct WebOwner(pub Arc<NativeWeb>);
impl Drop for WebOwner {
    fn drop(&mut self) {
        self.0.cancel_all();
    }
}
struct FlowOwner {
    submitted: n0_future::time::Instant,
    runtime: Arc<NativeWeb>,
    id: u64,
    cancel: CancellationToken,
}
impl Drop for FlowOwner {
    fn drop(&mut self) {
        let mut state = self.runtime.state.lock().unwrap();
        if let Some(flow) = state.flows.remove(&self.id) {
            if flow.completed {
                state.completed = state.completed.saturating_add(1);
            } else {
                state.failed = state.failed.saturating_add(1);
                state.last_failure_phase = Some(flow.phase);
            }
            flow.cancel.cancel();
            if let Some(connection) = flow.connection {
                if flow.completed {
                    connection.end(b"Web operation completed");
                } else {
                    connection.abort(1, b"Web operation failed");
                }
            }
        }
        self.runtime.joined.notify_waiters();
    }
}
fn origin(value: &str) -> Result<String, ClientError> {
    let url = url::Url::parse(value)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("Web requires an HTTP(S) URL without user information".into());
    }
    Ok(url.origin().ascii_serialization())
}
struct ProviderConfig {
    origins: BTreeSet<String>,
    trust_roots_pem: Vec<String>,
    client: reqwest::Client,
    tls: Arc<rustls::ClientConfig>,
}

fn forward_header(name: &str) -> bool {
    !matches!(
        name.to_ascii_lowercase().as_str(),
        "host"
            | "connection"
            | "content-length"
            | "transfer-encoding"
            | "upgrade"
            | "proxy-authorization"
            | "proxy-authenticate"
            | "keep-alive"
            | "te"
            | "trailer"
    )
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

fn should_forward_header(name: &str, nominated: &BTreeSet<String>) -> bool {
    forward_header(name) && !nominated.contains(&name.to_ascii_lowercase())
}

fn forwarded_response_head(response: &reqwest::Response) -> Result<ResponseHead, ClientError> {
    let nominated = connection_nominated_headers(
        response
            .headers()
            .iter()
            .filter_map(|(name, value)| value.to_str().ok().map(|value| (name.as_str(), value))),
    );
    // Keep every end-to-end Location verbatim. Preview validates the complete
    // response and decides whether it may request another URL.
    Ok(ResponseHead {
        url: response.url().to_string(),
        status: response.status().as_u16(),
        headers: response
            .headers()
            .iter()
            .filter(|(name, _)| should_forward_header(name.as_str(), &nominated))
            .map(|(name, value)| Ok((name.to_string(), value.to_str()?.to_string())))
            .collect::<Result<Vec<_>, reqwest::header::ToStrError>>()?,
    })
}

/// Count only waits on the HTTP target. The business stream's backpressure
/// between these waits must not spend either the total or per-read budget.
async fn upstream<T>(
    remaining: &mut Duration,
    work: impl std::future::Future<Output = Result<T, reqwest::Error>>,
) -> Result<T, ClientError> {
    if remaining.is_zero() {
        return Err("Web upstream time budget exhausted".into());
    }
    let started = tokio::time::Instant::now();
    let result = tokio::time::timeout((*remaining).min(Duration::from_secs(15)), work).await;
    *remaining = remaining.saturating_sub(started.elapsed());
    Ok(result??)
}
impl NativeWeb {
    pub fn new(
        gate: crate::admission_gate::AdmissionGate,
        handles: Arc<std::sync::atomic::AtomicU64>,
    ) -> Arc<Self> {
        Arc::new(Self {
            handles,
            state: Default::default(),
            gate,
            tasks: Default::default(),
            connecting: Default::default(),
            joined: Default::default(),
        })
    }
    fn permitted(state: &State, access: &ServiceAccess, flow: &Flow) -> bool {
        web::peer_permitted(access, flow.peer)
            && (!flow.provider
                || access.member(access.local)
                    && access.permits_service(Service::Web, flow.peer)
                    && state.client.is_some()
                    && flow
                        .origin
                        .as_ref()
                        .is_none_or(|target| state.origins.contains(target)))
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn attach_proxy(
        &self,
        proxy: std::sync::Weak<crate::native_web_proxy::NativeWebProxy>,
    ) {
        self.state.lock().unwrap().proxy = Some(proxy);
    }

    pub fn enforce_access(&self, access: &ServiceAccess) {
        self.enforce_shared_access(Arc::new(access.clone()));
    }
    pub(crate) fn enforce_shared_access(&self, access: Arc<ServiceAccess>) {
        self.gate.update_service_policy(
            web::WEB_ALPN,
            access.guest_pairs_for(Service::Web),
            Default::default(),
        );
        #[cfg(not(target_arch = "wasm32"))]
        let proxy = {
            let mut state = self.state.lock().unwrap();
            for flow in state.flows.values() {
                if !Self::permitted(&state, &access, flow) {
                    flow.cancel.cancel();
                    if let Some(connection) = &flow.connection {
                        connection.abort(1, b"Web authorization ended");
                    }
                }
            }
            state.access = Some(access.clone());
            state.proxy.as_ref().and_then(std::sync::Weak::upgrade)
        };
        #[cfg(target_arch = "wasm32")]
        {
            let mut state = self.state.lock().unwrap();
            for flow in state.flows.values() {
                if !Self::permitted(&state, &access, flow) {
                    flow.cancel.cancel();
                    if let Some(connection) = &flow.connection {
                        connection.abort(1, b"Web authorization ended");
                    }
                }
            }
            state.access = Some(access);
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(proxy) = proxy {
            proxy.enforce_access(&access);
        }
    }
    fn claim(
        self: &Arc<Self>,
        peer: VerifyingKey,
        provider: bool,
    ) -> Result<FlowOwner, ClientError> {
        let mut state = self.state.lock().unwrap();
        let flow = Flow {
            peer,
            provider,
            origin: None,
            connection: None,
            cancel: CancellationToken::new(),
            phase: "connecting",
            completed: false,
        };
        if state.closed
            || state.flows.len() >= MAX_FLOWS
            || !state
                .access
                .as_ref()
                .is_some_and(|access| Self::permitted(&state, access, &flow))
        {
            return Err("Web service unavailable or busy".into());
        }
        let id = allocate_service_handle(&self.handles)?;
        let cancel = flow.cancel.clone();
        state.flows.insert(id, flow);
        Ok(FlowOwner {
            submitted: n0_future::time::Instant::now(),
            runtime: self.clone(),
            id,
            cancel,
        })
    }
    fn attach(&self, owner: &FlowOwner, connection: ServiceTransport) -> Result<(), ClientError> {
        let mut state = self.state.lock().unwrap();
        let flow = state
            .flows
            .get_mut(&owner.id)
            .ok_or("Web operation ended")?;
        if flow.cancel.is_cancelled() {
            connection.abort(1, b"Web cancelled");
            return Err("Web operation cancelled".into());
        }
        flow.connection = Some(connection);
        Ok(())
    }
    fn phase(&self, owner: &FlowOwner, phase: &'static str) {
        if let Some(flow) = self.state.lock().unwrap().flows.get_mut(&owner.id) {
            flow.phase = phase;
        }
    }
    fn completed(&self, owner: &FlowOwner) {
        if let Some(flow) = self.state.lock().unwrap().flows.get_mut(&owner.id) {
            flow.completed = true;
        }
    }
    fn awaiting_receipt(&self, owner: &FlowOwner) -> bool {
        self.state
            .lock()
            .unwrap()
            .flows
            .get(&owner.id)
            .is_some_and(|flow| {
                matches!(
                    flow.phase,
                    "awaiting_response_receipt" | "awaiting_socket_receipt"
                )
            })
    }
    fn authorized_client(
        &self,
        owner: &FlowOwner,
        url: &str,
    ) -> Result<reqwest::Client, ClientError> {
        let target = origin(url)?;
        let mut state = self.state.lock().unwrap();
        let flow = state
            .flows
            .get_mut(&owner.id)
            .ok_or("Web operation ended")?;
        flow.origin = Some(target);
        if flow.cancel.is_cancelled()
            || !state
                .access
                .as_ref()
                .is_some_and(|access| Self::permitted(&state, access, &state.flows[&owner.id]))
        {
            return Err("Web target not authorized".into());
        }
        state
            .client
            .clone()
            .ok_or_else(|| "Web service is off".into())
    }
    pub async fn receive(
        self: &Arc<Self>,
        connection: ServiceTransport,
    ) -> Result<(), ClientError> {
        let peer = VerifyingKey::from_bytes(connection.remote_id().as_bytes())?;
        let mut tasks = self.tasks.lock().await;
        while tasks.try_join_next().is_some() {}
        let owner = match self.claim(peer, true) {
            Ok(owner) => owner,
            Err(error) => {
                connection.abort(1, b"Web unavailable");
                return Err(error);
            }
        };
        self.attach(&owner, connection.clone())?;
        let runtime = self.clone();
        let peer_connection = connection.clone();
        tasks.spawn(async move {
            let disconnected = async {
                // A dropped caller stops its read half immediately. Once the
                // reply has been sent, the same stop can precede its receipt.
                if peer_connection.peer_end().await == PeerStreamEnd::ReleasedReader
                    && runtime.awaiting_receipt(&owner)
                {
                    std::future::pending::<()>().await;
                }
            };
            let result = tokio::select! {
                biased;
                _ = owner.cancel.cancelled() => Err("Web request cancelled".into()),
                result = runtime.serve(&owner, connection) => result,
                _ = disconnected => Err("Web peer ended before operation completed".into()),
            };
            if result.is_ok() {
                runtime.completed(&owner);
            }
        });
        Ok(())
    }
    async fn serve(
        &self,
        owner: &FlowOwner,
        connection: ServiceTransport,
    ) -> Result<(), ClientError> {
        self.phase(owner, "accepting_stream");
        let mut stream = connection.stream(false).await?;
        self.phase(owner, "reading_request");
        let request: RequestHead = web::read_head(&mut stream).await?;
        let body = web::read_body(&mut stream, web::MAX_REQUEST_BODY).await?;
        if request.socket {
            if !body.is_empty() {
                return Err("WebSocket opening body is not supported".into());
            }
            return self.serve_socket(owner, connection, stream, request).await;
        }
        self.phase(owner, "checking_target");
        let client = self.authorized_client(owner, &request.url)?;
        let method = reqwest::Method::from_bytes(request.method.as_bytes())?;
        if method == reqwest::Method::CONNECT {
            return Err("CONNECT is not a Web request".into());
        }
        let mut outgoing = client.request(method, &request.url).body(body);
        let req_nominated = connection_nominated_headers(
            request
                .headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
        );
        for (name, value) in request.headers {
            if should_forward_header(&name, &req_nominated) {
                outgoing = outgoing.header(name, value);
            }
        }
        self.phase(owner, "requesting_target");
        let mut upstream_budget = Duration::from_secs(30);
        let mut response = upstream(&mut upstream_budget, outgoing.send()).await?;
        let head = forwarded_response_head(&response)?;
        self.phase(owner, "writing_response");
        web::write_head(&mut stream, &head).await?;
        let mut received = 0;
        while let Some(chunk) = upstream(&mut upstream_budget, response.chunk()).await? {
            received += chunk.len();
            if received > web::MAX_BODY {
                return Err("Web response too large".into());
            }
            for bytes in chunk.chunks(crate::data_stream::CHUNK_BYTES) {
                stream.write_chunk(bytes).await?;
            }
        }
        self.phase(owner, "awaiting_response_receipt");
        stream.write_chunk(&[]).await?;
        stream.finish()?;
        // finish() queues a FIN; closing the connection here would discard
        // queued final bytes. The consumer closes only after reading the
        // complete bounded response, and marks failed reads with another code.
        if !tokio::time::timeout(
            Duration::from_secs(30),
            connection.received(b"Web operation completed", stream.read_chunk()),
        )
        .await?
        {
            return Err("Web consumer did not complete response receipt".into());
        }
        Ok(())
    }
    fn build_provider_config(
        targets: Vec<String>,
        roots: Vec<String>,
    ) -> Result<ProviderConfig, ClientError> {
        if targets.is_empty() || targets.len() > 32 || roots.len() > 8 {
            return Err("invalid Web configuration".into());
        }
        let origins = targets
            .iter()
            .map(|target| origin(target))
            .collect::<Result<BTreeSet<_>, _>>()?;
        // Configure this service's client explicitly. Do not install a process
        // global provider or change the crypto defaults of existing SDK users.
        let mut certificates =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        for root in &roots {
            if root.len() > 64 * 1024 {
                return Err("Web trust root too large".into());
            }
            let certs =
                rustls_pemfile::certs(&mut root.as_bytes()).collect::<Result<Vec<_>, _>>()?;
            if certs.is_empty() {
                return Err("Web trust root has no certificate".into());
            }
            for cert in certs {
                certificates.add(cert)?;
            }
        }
        let tls =
            rustls::ClientConfig::builder_with_provider(crate::endpoint_crypto::tls256_provider())
                .with_protocol_versions(&[&rustls::version::TLS13])?
                .with_root_certificates(certificates)
                .with_no_client_auth();
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .pool_max_idle_per_host(0)
            .tls_sslkeylogfile(false)
            .tls_backend_preconfigured(tls.clone());
        let client = client.build()?;
        Ok(ProviderConfig {
            origins,
            trust_roots_pem: roots,
            client,
            tls: Arc::new(tls),
        })
    }

    fn is_closed(&self) -> bool {
        self.state.lock().unwrap().closed
    }

    fn install_provider_config(&self, config: ProviderConfig) -> Result<(), ClientError> {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return Err("Web host closed".into());
        }
        state.origins = config.origins;
        state.trust_roots_pem = config.trust_roots_pem;
        state.client = Some(config.client);
        state.tls = Some(config.tls);
        Ok(())
    }
    pub(crate) fn provider_enabled(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.client.is_some() && !state.closed
    }

    pub fn status(&self) -> Value {
        let state = self.state.lock().unwrap();
        json!({"provider":true,"enabled":state.client.is_some() && !state.closed,"origins":state.origins,
            "active_flows":state.flows.len(),"max_flows":MAX_FLOWS,"max_response_bytes":web::MAX_BODY,
            "completed":state.completed,"failed":state.failed,"last_failure_phase":state.last_failure_phase,
            "request_handles":state.requests.len()+state.responses.len(),"max_request_handles":MAX_FLOWS,
            "streaming_response_handles":state.responses.len(),"response_queue_capacity":web::RESPONSE_QUEUE_CAPACITY,
            "response_chunk_bytes":crate::data_stream::CHUNK_BYTES,
            "socket_handles":state.sockets.len(),"max_socket_message_bytes":web::MAX_SOCKET_MESSAGE,"socket_queue_capacity":16})
    }
    fn cancel_provider(&self) {
        let state = self.state.lock().unwrap();
        for flow in state.flows.values().filter(|flow| flow.provider) {
            flow.cancel.cancel();
            if let Some(connection) = &flow.connection {
                connection.abort(1, b"Web provider disabled");
            }
        }
    }
    async fn wait_provider_flows_stopped(&self) {
        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notified = self.joined.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !self
                    .state
                    .lock()
                    .unwrap()
                    .flows
                    .values()
                    .any(|flow| flow.provider)
                {
                    break;
                }
                notified.await;
            }
        })
        .await;
    }
    fn cancel_all(&self) {
        let state = self.state.lock().unwrap();
        for response in state.responses.values() {
            response.cancel.cancel();
        }
        for flow in state.flows.values() {
            flow.cancel.cancel();
            if let Some(connection) = &flow.connection {
                connection.abort(1, b"Web host stopped");
            }
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) async fn wait_flow_ended(&self, id: u64) {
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

    pub async fn close(&self) -> Result<(), ClientError> {
        #[cfg(not(target_arch = "wasm32"))]
        let proxy = {
            let mut state = self.state.lock().unwrap();
            state.closed = true;
            state.proxy.as_ref().and_then(std::sync::Weak::upgrade)
        };
        #[cfg(target_arch = "wasm32")]
        {
            self.state.lock().unwrap().closed = true;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(proxy) = proxy {
            proxy.close_all().await;
        }
        self.cancel_all();
        self.state.lock().unwrap().sockets.clear();
        let mut tasks = self.tasks.lock().await;
        while tasks.join_next().await.is_some() {}
        self.state.lock().unwrap().requests.clear();
        self.state.lock().unwrap().responses.clear();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notified = self.joined.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.state.lock().unwrap().flows.is_empty() {
                    break;
                }
                notified.await;
            }
        })
        .await?;
        Ok(())
    }
}

impl NativeClient {
    pub async fn enable_web(
        &self,
        targets: Vec<String>,
        trust_roots_pem: Vec<String>,
    ) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        client_runtime.require_ready()?;
        let config = NativeWeb::build_provider_config(targets, trust_roots_pem)?;
        if client_runtime.web.is_closed() {
            return Err("Web host closed".into());
        }
        let node = client_runtime.node.lock().await;
        let mut services = client_runtime.services.lock().await;
        let access = services.access_shared(&node)?;
        if !access.member(access.local) {
            return Err("only members provide Web".into());
        }
        if let Some(change) = access.declaration_change(Service::Web, true, true) {
            services.apply(&node, &client_runtime.files, change).await?;
        }
        let updated_access = services.access_shared(&node)?;
        client_runtime.web.install_provider_config(config)?;
        client_runtime.web.enforce_shared_access(updated_access);
        Ok(client_runtime.web.status())
    }
    pub async fn disable_web(&self) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        {
            let mut state = client_runtime.web.state.lock().unwrap();
            state.client = None;
            state.tls = None;
            state.origins.clear();
            state.trust_roots_pem.clear();
        }
        client_runtime.web.cancel_provider();
        client_runtime.web.wait_provider_flows_stopped().await;
        let node = client_runtime.node.lock().await;
        let mut services = client_runtime.services.lock().await;
        let access = services.access_shared(&node)?;
        if let Some(change) = access.declaration_change(Service::Web, true, false) {
            services.apply(&node, &client_runtime.files, change).await?;
        }
        Ok(client_runtime.web.status())
    }
    pub fn web_status(&self) -> Value {
        let client_runtime = self.runtime();
        client_runtime.web.status()
    }

    /// Return the currently configured and sorted local provider Web Origins,
    /// or an empty list when the local Web provider is disabled or closed.
    pub fn web_origins(&self) -> Vec<String> {
        let client_runtime = self.runtime();
        let state = client_runtime
            .web
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if state.client.is_some() && !state.closed {
            state.origins.iter().cloned().collect()
        } else {
            Vec::new()
        }
    }

    /// Return the currently configured PEM trust roots for the local Web provider.
    pub fn web_trust_roots_pem(&self) -> Vec<String> {
        let client_runtime = self.runtime();
        let state = client_runtime
            .web
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if state.client.is_some() && !state.closed {
            state.trust_roots_pem.clone()
        } else {
            Vec::new()
        }
    }

    /// Configure local provider Web Origins; an empty list disables the local Web provider.
    pub async fn configure_web_origins(
        &self,
        origins: Vec<String>,
        trust_roots_pem: Vec<String>,
    ) -> Result<(bool, Vec<String>), ClientError> {
        if origins.is_empty() {
            self.disable_web().await?;
            Ok((false, Vec::new()))
        } else {
            self.enable_web(origins, trust_roots_pem).await?;
            Ok((true, self.web_origins()))
        }
    }

    /// Open an on-demand local loopback HTTP/WebSocket proxy session for a remote intranet Web URL.
    #[cfg_attr(target_arch = "wasm32", allow(clippy::unused_async))]
    pub async fn open_web_proxy(
        &self,
        peer: EndpointAddr,
        target_url: &str,
    ) -> Result<miocube_types::host_ipc::WebProxySessionDto, ClientError> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let client_runtime = self.runtime();
            client_runtime.require_ready()?;
            let peer_key = VerifyingKey::from_bytes(peer.id.as_bytes())?;
            let access = {
                let node = client_runtime.node.lock().await;
                client_runtime.services.lock().await.access_shared(&node)?
            };
            client_runtime.web.enforce_shared_access(access.clone());
            if !web::peer_permitted(&access, peer_key) {
                return Err("Web peer not authorized".into());
            }
            client_runtime
                .web_proxy
                .open_session(
                    Arc::downgrade(&client_runtime),
                    peer,
                    peer_key,
                    target_url,
                    &access,
                )
                .await
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (peer, target_url);
            Err("Web proxy is not supported on wasm32".into())
        }
    }

    /// Close an active local loopback Web proxy session by ID.
    #[cfg_attr(target_arch = "wasm32", allow(clippy::unused_async))]
    pub async fn close_web_proxy(&self, id: &str) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.runtime().web_proxy.close_session(id).await
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = id;
            false
        }
    }
    pub async fn request_web(
        &self,
        address: EndpointAddr,
        request: WebRequest,
    ) -> Result<WebResponse, ClientError> {
        let client_runtime = self.runtime();
        let owner = Self::prepare_web_request(&client_runtime, &address, &request).await?;
        NativeWeb::exchange(
            client_runtime.web.clone(),
            client_runtime.resources.clone(),
            owner,
            address,
            request,
        )
        .await
    }
    async fn prepare_web_request(
        client_runtime: &NativeClientRuntime,
        address: &EndpointAddr,
        request: &WebRequest,
    ) -> Result<FlowOwner, ClientError> {
        client_runtime.require_ready()?;
        origin(&request.url)?;
        let peer = VerifyingKey::from_bytes(address.id.as_bytes())?;
        let node = client_runtime.node.lock().await;
        let access = client_runtime.services.lock().await.access_shared(&node)?;
        client_runtime.web.enforce_shared_access(access);
        client_runtime.web.claim(peer, false)
    }
    /// Start a bounded HTTP operation without blocking the host control loop.
    /// Results occupy a slot until read or cancelled, including completed work.
    pub async fn begin_web_request(
        &self,
        address: EndpointAddr,
        request: WebRequest,
    ) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        let owner = Self::prepare_web_request(&client_runtime, &address, &request).await?;
        let mut tasks = client_runtime.web.tasks.lock().await;
        while tasks.try_join_next().is_some() {}
        let id = owner.id;
        let slot = Arc::new(RequestSlot {
            cancel: owner.cancel.clone(),
            result: Mutex::new(None),
            done: AtomicBool::new(false),
            joined: Default::default(),
        });
        {
            let mut state = client_runtime.web.state.lock().unwrap();
            if state.closed || state.requests.len() + state.responses.len() >= MAX_FLOWS {
                return Err("Web request handle limit reached".into());
            }
            state.requests.insert(id, slot.clone());
        }
        let runtime = client_runtime.web.clone();
        let resources = client_runtime.resources.clone();
        tasks.spawn(async move {
            let result = NativeWeb::exchange(runtime, resources, owner, address, request).await;
            *slot.result.lock().unwrap() =
                Some(result.map_err(|_| "Web request failed".to_string()));
            slot.done.store(true, Ordering::Release);
            slot.joined.notify_waiters();
        });
        Ok(json!({"id":id.to_string(),"pending":true}))
    }
    /// Consume a completed response, or report that its owner is still running.
    pub fn web_request_result(&self, id: &str) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        let id = id.parse::<u64>()?;
        let slot = {
            let mut state = client_runtime.web.state.lock().unwrap();
            let std::collections::btree_map::Entry::Occupied(entry) = state.requests.entry(id)
            else {
                return Err("unknown Web request handle".into());
            };
            if !entry.get().done.load(Ordering::Acquire) {
                return Ok(json!({"pending":true}));
            }
            entry.remove()
        };
        let result = slot
            .result
            .lock()
            .unwrap()
            .take()
            .ok_or("Web request result unavailable")?;
        match result {
            Ok(response) => Ok(json!({"pending":false,"response":response})),
            Err(error) => Err(error.into()),
        }
    }
    pub async fn cancel_web_request(&self, id: &str) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        let id = id.parse::<u64>()?;
        let response = client_runtime
            .web
            .state
            .lock()
            .unwrap()
            .responses
            .remove(&id);
        if let Some(response) = response {
            response.cancel_and_join().await?;
            return Ok(json!({"cancelled":true,"joined":true}));
        }
        let slot = client_runtime
            .web
            .state
            .lock()
            .unwrap()
            .requests
            .remove(&id)
            .ok_or("unknown Web request handle")?;
        slot.cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notified = slot.joined.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if slot.done.load(Ordering::Acquire) {
                    break;
                }
                notified.await;
            }
        })
        .await?;
        Ok(json!({"cancelled":true,"joined":true}))
    }

    /// Begin a response without retaining its complete body. The content host
    /// reads head/chunk/finished events and cancels an abandoned handle.
    pub async fn begin_web_response(
        &self,
        address: EndpointAddr,
        request: WebRequest,
    ) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        let owner = Self::prepare_web_request(&client_runtime, &address, &request).await?;
        let mut tasks = client_runtime.web.tasks.lock().await;
        while tasks.try_join_next().is_some() {}
        let id = owner.id;
        let (slot, sender) = web::ResponseSlot::new(owner.cancel.clone());
        {
            let mut state = client_runtime.web.state.lock().unwrap();
            if state.closed || state.requests.len() + state.responses.len() >= MAX_FLOWS {
                return Err("Web request handle limit reached".into());
            }
            state.responses.insert(id, slot.clone());
        }
        let runtime = client_runtime.web.clone();
        let resources = client_runtime.resources.clone();
        tasks.spawn(async move {
            let _ = NativeWeb::stream_response(runtime, resources, owner, address, request, sender)
                .await;
            slot.finish();
        });
        Ok(json!({"id":id.to_string(),"pending":true}))
    }

    /// Poll one bounded response event; finished/error consumes the handle.
    pub async fn read_web_response(&self, id: &str) -> Result<Value, ClientError> {
        let client_runtime = self.runtime();
        let id = id.parse::<u64>()?;
        let slot = client_runtime
            .web
            .state
            .lock()
            .unwrap()
            .responses
            .get(&id)
            .cloned()
            .ok_or("unknown Web response handle")?;
        let (terminal, response) = slot.read().await;
        if terminal {
            client_runtime
                .web
                .state
                .lock()
                .unwrap()
                .responses
                .remove(&id);
        }
        response.map_err(ClientError::from)
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct WebProxyResponseStream {
    pub(crate) rx: tokio::sync::mpsc::Receiver<web::ResponseEvent>,
    pub(crate) cancel: tokio_util::sync::DropGuard,
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct WebProxySocketStream {
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) outgoing: tokio::sync::mpsc::Sender<web::WebSocketMessage>,
    pub(crate) incoming: tokio::sync::mpsc::Receiver<web::WebSocketMessage>,
    pub(crate) cancel: CancellationToken,
    pub(crate) web: Arc<NativeWeb>,
    pub(crate) flow_id: u64,
}

#[cfg(not(target_arch = "wasm32"))]
impl WebProxySocketStream {
    pub(crate) async fn close(self) {
        let _ = web::close_socket(
            &self.cancel,
            &self.outgoing,
            self.web.wait_flow_ended(self.flow_id),
            || {},
        )
        .await;
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for WebProxySocketStream {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn validate_ws_origin(url: &str) -> Result<String, ClientError> {
    let mut parsed = url::Url::parse(url)?;
    let scheme = match parsed.scheme() {
        "ws" => "http",
        "wss" => "https",
        _ => return Err("WebSocket requires ws or wss".into()),
    };
    parsed
        .set_scheme(scheme)
        .map_err(|_| "invalid WebSocket URL")?;
    origin(parsed.as_str())
}

#[cfg(not(target_arch = "wasm32"))]
impl NativeClientRuntime {
    pub(crate) async fn open_web_proxy_response(
        self: &Arc<Self>,
        address: EndpointAddr,
        request: WebRequest,
    ) -> Result<WebProxyResponseStream, ClientError> {
        let owner = NativeClient::prepare_web_request(self, &address, &request).await?;
        let cancel = owner.cancel.clone().drop_guard();
        let (sender, rx) = tokio::sync::mpsc::channel(web::RESPONSE_QUEUE_CAPACITY);
        let mut tasks = self.web.tasks.lock().await;
        while tasks.try_join_next().is_some() {}
        if self.web.is_closed() {
            return Err("Web host closed".into());
        }
        let runtime = self.web.clone();
        let resources = self.resources.clone();
        tasks.spawn(async move {
            let result = NativeWeb::stream_response(
                runtime,
                resources,
                owner,
                address,
                request,
                sender.clone(),
            )
            .await;
            if result.is_err() {
                let _ = sender.try_send(web::ResponseEvent::Failed);
            }
        });
        Ok(WebProxyResponseStream { rx, cancel })
    }

    pub(crate) async fn open_web_proxy_socket(
        self: &Arc<Self>,
        address: EndpointAddr,
        url: String,
        headers: Vec<(String, String)>,
    ) -> Result<WebProxySocketStream, ClientError> {
        self.require_ready()?;
        validate_ws_origin(&url)?;
        let peer = VerifyingKey::from_bytes(address.id.as_bytes())?;
        let access = {
            let node = self.node.lock().await;
            self.services.lock().await.access_shared(&node)?
        };
        self.web.enforce_shared_access(access);
        let owner = self.web.claim(peer, false)?;
        let (connection, stream, ready) = tokio::select! {
            biased;
            _ = owner.cancel.cancelled() => return Err("WebSocket opening cancelled".into()),
            result = async {
                let connection = self.web.contact(&self.resources, &owner, address).await?;
                self.web.attach(&owner, connection.clone())?;
                let (stream, ready) =
                    web::open_socket_on_stream(connection.stream(true).await?, url, headers)
                        .await?;
                Ok::<_, ClientError>((connection, stream, ready))
            } => result?,
        };
        let (outgoing_tx, outgoing_rx) = tokio::sync::mpsc::channel(16);
        let (incoming_tx, incoming_rx) = tokio::sync::mpsc::channel(16);
        let flow_id = owner.id;
        let cancel = owner.cancel.clone();
        let mut tasks = self.web.tasks.lock().await;
        while tasks.try_join_next().is_some() {}
        if self.web.is_closed() || owner.cancel.is_cancelled() {
            return Err("WebSocket opening cancelled".into());
        }
        let runtime = self.web.clone();
        tasks.spawn(async move {
            let (mut writer, mut reader) = stream.split();
            let completed = tokio::select! {
                biased;
                _ = owner.cancel.cancelled() => false,
                result = web::consume_socket(
                    &mut writer,
                    &mut reader,
                    outgoing_rx,
                    &incoming_tx,
                    connection.is_member(),
                ) => result.is_ok(),
                _ = connection.closed() => false,
            };
            if completed {
                runtime.completed(&owner);
            }
        });
        Ok(WebProxySocketStream {
            headers: ready.headers,
            outgoing: outgoing_tx,
            incoming: incoming_rx,
            cancel,
            web: self.web.clone(),
            flow_id,
        })
    }
}
impl NativeWeb {
    async fn contact(
        &self,
        resources: &crate::resources::ResourceEndpoint,
        owner: &FlowOwner,
        address: EndpointAddr,
    ) -> Result<ServiceTransport, ClientError> {
        let deadline = resources.contact_deadline_from(owner.submitted);
        self.connecting
            .connect_until(resources, address, MemberService::Web, deadline)
            .await
    }

    async fn stream_response(
        runtime: Arc<Self>,
        resources: Arc<crate::resources::ResourceEndpoint>,
        owner: FlowOwner,
        address: EndpointAddr,
        request: WebRequest,
        events: tokio::sync::mpsc::Sender<web::ResponseEvent>,
    ) -> Result<(), ClientError> {
        tokio::select! {
            biased;
            _ = owner.cancel.cancelled() => Err("Web request cancelled".into()),
            result = async {
                let connection = runtime.contact(&resources, &owner, address).await?;
                runtime.attach(&owner, connection.clone())?;
                runtime.phase(&owner, "streaming_response");
                let (response, mut body) = web::begin_response(connection.stream(true).await?, request, connection.is_member()).await?;
                events.send(web::ResponseEvent::Head { response }).await?;
                while let Some(body) = body.next().await? {
                    events.send(web::ResponseEvent::Chunk { body }).await?;
                }
                events.send(web::ResponseEvent::Finished).await?;
                runtime.completed(&owner);
                Ok::<_, ClientError>(())
            } => result,
        }
    }

    async fn exchange(
        runtime: Arc<Self>,
        resources: Arc<crate::resources::ResourceEndpoint>,
        owner: FlowOwner,
        address: EndpointAddr,
        request: WebRequest,
    ) -> Result<WebResponse, ClientError> {
        tokio::select! {
            biased;
            _ = owner.cancel.cancelled() => Err("Web request cancelled".into()),
            result = async {
                let connection = runtime.contact(&resources, &owner, address).await?;
                runtime.attach(&owner, connection.clone())?;
                runtime.phase(&owner, "exchanging_response");
                let response = web::request_on_stream(connection.stream(true).await?, request, connection.is_member()).await?;
                runtime.completed(&owner);
                Ok::<_, ClientError>(response)
            } => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{admission_gate::AdmissionGate, admission_proof::AdmissionScope};
    use std::sync::atomic::AtomicU64;

    fn test_web() -> Arc<NativeWeb> {
        let local_id = iroh::SecretKey::from_bytes(&[7u8; 32]).public();
        let gate = AdmissionGate::new(local_id, AdmissionScope::new([1u8; 32], 1), None);
        NativeWeb::new(gate, Arc::new(AtomicU64::new(1)))
    }

    fn test_peer(seed: u8) -> VerifyingKey {
        VerifyingKey::from_bytes(iroh::SecretKey::from_bytes(&[seed; 32]).public().as_bytes())
            .unwrap()
    }

    #[tokio::test]
    async fn cancel_provider_only_stops_provider_flows_and_preserves_consumer_flows() {
        let web = test_web();
        let peer_a = test_peer(11);
        let peer_b = test_peer(22);
        let provider_cancel = CancellationToken::new();
        let consumer_cancel = CancellationToken::new();
        let (response_slot, _sender) = web::ResponseSlot::new(consumer_cancel.clone());
        let request_slot = Arc::new(RequestSlot {
            cancel: consumer_cancel.clone(),
            result: Mutex::new(None),
            done: AtomicBool::new(false),
            joined: Default::default(),
        });

        let provider_owner = FlowOwner {
            submitted: n0_future::time::Instant::now(),
            runtime: web.clone(),
            id: 1,
            cancel: provider_cancel.clone(),
        };
        let consumer_owner = FlowOwner {
            submitted: n0_future::time::Instant::now(),
            runtime: web.clone(),
            id: 2,
            cancel: consumer_cancel.clone(),
        };
        {
            let mut state = web.state.lock().unwrap();
            state.flows.insert(
                1,
                Flow {
                    peer: peer_a,
                    provider: true,
                    origin: Some("http://127.0.0.1:8080".into()),
                    connection: None,
                    cancel: provider_cancel.clone(),
                    phase: "serving",
                    completed: false,
                },
            );
            state.flows.insert(
                2,
                Flow {
                    peer: peer_b,
                    provider: false,
                    origin: None,
                    connection: None,
                    cancel: consumer_cancel.clone(),
                    phase: "streaming_response",
                    completed: false,
                },
            );
            state.responses.insert(2, response_slot.clone());
            state.requests.insert(3, request_slot.clone());
        }

        web.cancel_provider();
        assert!(provider_cancel.is_cancelled());
        assert!(!consumer_cancel.is_cancelled());
        assert!(!response_slot.cancel.is_cancelled());
        assert!(!request_slot.cancel.is_cancelled());

        let wait = web.wait_provider_flows_stopped();
        let drop_provider = async {
            tokio::task::yield_now().await;
            drop(provider_owner);
        };
        tokio::join!(wait, drop_provider);

        // Consumer flow remains active while provider flow has drained.
        assert!(!consumer_cancel.is_cancelled());
        assert!(web.state.lock().unwrap().flows.contains_key(&2));
        assert!(!web.state.lock().unwrap().flows.contains_key(&1));
        drop(consumer_owner);
    }

    #[test]
    fn build_and_install_provider_config_keeps_state_clean_until_commit() {
        let web = test_web();
        assert!(!web.provider_enabled());
        assert!(NativeWeb::build_provider_config(vec![], vec![]).is_err());
        assert!(!web.provider_enabled());

        let config =
            NativeWeb::build_provider_config(vec!["http://127.0.0.1:8080/app".into()], vec![])
                .unwrap();
        // Building config must not mutate NativeWeb state before declaration succeeds.
        assert!(!web.provider_enabled());
        assert!(web.state.lock().unwrap().origins.is_empty());

        web.install_provider_config(config).unwrap();
        assert!(web.provider_enabled());
        assert!(
            web.state
                .lock()
                .unwrap()
                .origins
                .contains("http://127.0.0.1:8080")
        );

        web.state.lock().unwrap().closed = true;
        let next =
            NativeWeb::build_provider_config(vec!["http://127.0.0.1:9090".into()], vec![]).unwrap();
        assert!(web.install_provider_config(next).is_err());
    }

    #[test]
    fn connection_nominated_hop_by_hop_headers_are_filtered() {
        let headers = [
            ("Connection", "keep-alive, X-Hop-Secret, X-Temp"),
            ("X-Hop-Secret", "drop-me"),
            ("X-Temp", "drop-me-too"),
            ("X-App-Header", "keep-me"),
            ("Transfer-Encoding", "chunked"),
        ];
        let nominated = connection_nominated_headers(headers);
        assert!(!should_forward_header("Connection", &nominated));
        assert!(!should_forward_header("x-hop-secret", &nominated));
        assert!(!should_forward_header("X-Temp", &nominated));
        assert!(!should_forward_header("Transfer-Encoding", &nominated));
        assert!(should_forward_header("X-App-Header", &nominated));
    }

    #[tokio::test]
    async fn forwards_redirect_head_without_following_or_merging_location()
    -> Result<(), ClientError> {
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
        };
        for (headers, expected) in [
            ("Location: /docs/\r\n", Some("/docs/")),
            ("Location: /docs/\r\nLocation: /another/\r\n", None),
            ("Location: /docs/\r\nConnection: Location, close\r\n", None),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let url = format!("http://{}/docs", listener.local_addr()?);
            let config = NativeWeb::build_provider_config(vec![url.clone()], Vec::new())?;
            let server = async {
                let (socket, _) = listener.accept().await?;
                drop(listener); // A followed redirect would need a new connection.
                let mut socket = BufReader::new(socket);
                let mut line = Vec::new();
                socket.read_until(b'\n', &mut line).await?;
                assert!(line.starts_with(b"GET /docs HTTP/1.1"));
                while line.as_slice() != b"\r\n" {
                    line.clear();
                    if socket.read_until(b'\n', &mut line).await? == 0 {
                        return Err("incomplete upstream request".into());
                    }
                }
                let response = format!("HTTP/1.1 302 Found\r\nContent-Length: 0\r\n{headers}\r\n");
                socket.get_mut().write_all(response.as_bytes()).await?;
                Ok::<_, ClientError>(())
            };
            let request = async {
                let mut response = config.client.get(&url).send().await?;
                let head = forwarded_response_head(&response)?;
                assert!(response.chunk().await?.is_none());
                assert_eq!(head.url, url);
                assert_eq!(head.status, 302);
                if let Some(location) = expected {
                    assert_eq!(
                        head.preview_disposition()?,
                        web::PreviewDisposition::Redirect { location }
                    );
                } else {
                    assert!(head.preview_disposition().is_err());
                }
                Ok::<_, ClientError>(())
            };
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::try_join!(server, request)
            })
            .await??;
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wait_provider_flows_stopped_does_not_lose_concurrent_wakeup() {
        let web = test_web();
        let peer = test_peer(33);
        let started = std::time::Instant::now();
        for id in 1..=200u64 {
            let cancel = CancellationToken::new();
            let owner = FlowOwner {
                submitted: n0_future::time::Instant::now(),
                runtime: web.clone(),
                id,
                cancel: cancel.clone(),
            };
            web.state.lock().unwrap().flows.insert(
                id,
                Flow {
                    peer,
                    provider: true,
                    origin: Some("http://127.0.0.1:8080".into()),
                    connection: None,
                    cancel,
                    phase: "serving",
                    completed: false,
                },
            );
            let dropper = tokio::spawn(async move {
                drop(owner);
            });
            web.wait_provider_flows_stopped().await;
            dropper.await.unwrap();
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "lost wakeup would stall for the 5s wait_provider_flows_stopped timeout"
        );
    }
}

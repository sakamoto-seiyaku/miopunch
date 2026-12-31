//! Bounded native diagnostics shared by CLI and UI.
//!
//! A local address is not proof of Internet access. UDP and NAT properties
//! require observations on the relevant UDP socket. Probes must be async and
//! cancellation-safe; gateway probing is opt-in.
use futures_util::{StreamExt, stream::FuturesUnordered};
use iroh::endpoint::{RestrictedEndpoint, UdpObservation};
pub use miocube_types::host_ipc::RelayProbeOutcome;
use n0_watcher::Watcher as _;
use serde::{Deserialize, Serialize};
use std::{
    future::Future,
    io,
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub type ProbeFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ObservedEndpoint {
    pub address: SocketAddr,
    pub mapping_varies_by_dest_ip: Option<bool>,
}

/// None means not measured, not unavailable.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PortMappingSummary {
    pub upnp: Option<bool>,
    pub nat_pmp: Option<bool>,
    pub pcp: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayLatencyEntry {
    /// Public host name; caller-provided arbitrary labels are not retained.
    pub name: String,
    /// Scheme, host and port only.
    pub url: String,
    #[serde(flatten)]
    pub probe: RelayProbeOutcome,
    pub preferred: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum NetcheckSummaryCode {
    DirectReady,
    SymmetricNatRelayFallback,
    RelayOnly,
    UdpRestricted,
    Offline,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NetcheckReport {
    pub captured_at_unix_ms: u64,
    /// True only when a UDP observation succeeded, not when a socket bound.
    pub udp_available: bool,
    pub local_ipv4: Option<bool>,
    pub local_ipv6: Option<bool>,
    pub ipv4: Option<ObservedEndpoint>,
    pub ipv6: Option<ObservedEndpoint>,
    pub mapping_varies_by_dest_ip: Option<bool>,
    pub hairpinning: Option<bool>,
    pub port_mapping: PortMappingSummary,
    pub preferred_relay: Option<String>,
    pub relays: Vec<RelayLatencyEntry>,
    pub captive_portal_suspected: Option<bool>,
    pub summary_zh: String,
    pub summary_code: NetcheckSummaryCode,
    pub diagnostics_redacted: bool,
}

fn summary(code: NetcheckSummaryCode) -> &'static str {
    match code {
        NetcheckSummaryCode::DirectReady => "UDP 观测成功，可尝试直连；实际连接仍需验证。",
        NetcheckSummaryCode::SymmetricNatRelayFallback => "UDP 映射随目标变化，可使用中继回退。",
        NetcheckSummaryCode::RelayOnly => "未观测到 UDP，中继可达。",
        NetcheckSummaryCode::UdpRestricted => "UDP 映射随目标变化，未发现可达中继。",
        NetcheckSummaryCode::Offline => "未观测到 UDP 或可达中继；无法判断是否离线。",
    }
}

impl NetcheckReport {
    // Rebuild free-form fields even for reports modified or deserialized by callers.
    fn sanitized(&self) -> Self {
        let mut report = self.clone();
        for (index, relay) in report.relays.iter_mut().enumerate() {
            let origin = public_origin(&relay.url);
            relay.url = origin
                .as_ref()
                .map(|(url, _)| url.to_string())
                .unwrap_or_default();
            relay.name = origin
                .map(|(_, host)| host)
                .unwrap_or_else(|| format!("Relay {}", index + 1));
        }
        report.preferred_relay = report
            .relays
            .iter()
            .find(|r| r.preferred && r.probe.rtt_ms().is_some())
            .map(|r| r.name.clone());
        report.summary_zh = summary(report.summary_code).into();
        report.diagnostics_redacted = true;
        report
    }

    pub fn to_sanitized_json(&self) -> String {
        serde_json::to_string_pretty(&self.sanitized()).unwrap_or_else(|_| "{}".into())
    }

    pub fn format_human(&self) -> String {
        let report = self.sanitized();
        let option = |value: Option<bool>| match value {
            Some(true) => "是",
            Some(false) => "否",
            None => "未知",
        };
        let endpoint = |value: &Option<ObservedEndpoint>| {
            value
                .as_ref()
                .map(|v| v.address.to_string())
                .unwrap_or_else(|| "未知".into())
        };
        let mut out = format!(
            "网络体检\n  本地 IPv4:       {}\n  本地 IPv6:       {}\n  UDP 观测:        {}\n  公网 IPv4:       {}\n  公网 IPv6:       {}\n  映射随目标变化:  {}\n  NAT 回环:        {}\n  UPnP / NAT-PMP / PCP: {} / {} / {}\n  强制门户疑似:    {}\n  结论:            {}\n",
            option(report.local_ipv4),
            option(report.local_ipv6),
            if report.udp_available {
                "成功"
            } else {
                "未成功"
            },
            endpoint(&report.ipv4),
            endpoint(&report.ipv6),
            option(report.mapping_varies_by_dest_ip),
            option(report.hairpinning),
            option(report.port_mapping.upnp),
            option(report.port_mapping.nat_pmp),
            option(report.port_mapping.pcp),
            option(report.captive_portal_suspected),
            report.summary_zh
        );
        for relay in &report.relays {
            let latency = match relay.probe {
                RelayProbeOutcome::NotProbed => "未探测".into(),
                RelayProbeOutcome::TimedOut => "探测超时".into(),
                RelayProbeOutcome::Unreachable => "不可达".into(),
                RelayProbeOutcome::Reachable { rtt_ms } => format!("{rtt_ms} ms"),
            };
            out.push_str(&format!(
                "  Relay {}: {} ({}){}\n",
                relay.name,
                latency,
                relay.url,
                if relay.preferred { " [首选]" } else { "" }
            ));
        }
        out
    }
}

/// A UDP observation, not TCP STUN. A destination-dependent mapping result
/// requires comparable observations on the same socket to distinct target IPs.
#[derive(Debug, Clone, Default)]
pub struct NatObservation {
    pub ipv4: Option<ObservedEndpoint>,
    pub ipv6: Option<ObservedEndpoint>,
    pub mapping_varies_by_dest_ip: Option<bool>,
    pub hairpinning: Option<bool>,
    pub captive_portal_suspected: Option<bool>,
}

impl NatObservation {
    pub(crate) fn from_endpoint(endpoint: &RestrictedEndpoint) -> Self {
        Self::from_snapshot(&endpoint.udp_observation().get())
    }

    fn from_snapshot(snapshot: &UdpObservation) -> Self {
        let UdpObservation::Fresh {
            addresses,
            mapping_varies_by_dest,
            ..
        } = snapshot
        else {
            return Self::default();
        };
        // A retained Fresh snapshot can expire or be superseded by a new network generation.
        if !snapshot.is_fresh() {
            return Self::default();
        }
        let observed = |address| ObservedEndpoint {
            address,
            // The aggregate comparison is not evidence for either family separately.
            mapping_varies_by_dest_ip: None,
        };
        Self {
            ipv4: addresses
                .iter()
                .copied()
                .find(SocketAddr::is_ipv4)
                .map(observed),
            ipv6: addresses
                .iter()
                .copied()
                .find(SocketAddr::is_ipv6)
                .map(observed),
            mapping_varies_by_dest_ip: *mapping_varies_by_dest,
            ..Self::default()
        }
    }
}

/// Convert existing UDP mapping samples from one socket and observation round.
pub fn mapping_varies_by_dest_ip(samples: &[crate::nat_mapping::MappingSample]) -> Option<bool> {
    let mut compared = false;
    for (i, a) in samples.iter().enumerate() {
        for b in &samples[i + 1..] {
            if a.destination.ip() != b.destination.ip() && a.mapped.is_ipv4() == b.mapped.is_ipv4()
            {
                compared = true;
                if a.mapped != b.mapped {
                    return Some(true);
                }
            }
        }
    }
    compared.then_some(false)
}

/// Default gateway results are unknown: repository policy defaults to disabled
/// and the native mapping integration currently validates NAT-PMP only.
pub trait NetcheckProbe: Send + Sync {
    fn observe_nat(&self) -> ProbeFuture<'_, NatObservation> {
        Box::pin(async { NatObservation::default() })
    }
    fn probe_port_mapping(&self) -> ProbeFuture<'_, PortMappingSummary> {
        Box::pin(async { PortMappingSummary::default() })
    }
    /// Called only when a slot is actually polled. Report setup skips separately
    /// from a started probe that timed out or failed.
    fn probe_relay<'a>(&'a self, url: &'a str) -> ProbeFuture<'a, RelayProbeOutcome>;
}

#[derive(Default)]
pub struct NetworkProbe;

const RELAY_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const HOST_RELAY_PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const HOST_NETCHECK_TIMEOUT: Duration = Duration::from_secs(10);
const WARM_RTT_CALIBRATION_TIMEOUT: Duration = Duration::from_secs(2);
const CONNECTED_RELAY_QAD_TIMEOUT: Duration = Duration::from_millis(1500);
const OBSERVATION_CACHE_MAX_AGE: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
enum RelayProtocols {
    HttpOnly,
    IncludeTcp,
}

impl NetcheckProbe for NetworkProbe {
    fn probe_relay<'a>(&'a self, url: &'a str) -> ProbeFuture<'a, RelayProbeOutcome> {
        network_relay_probe(url, RelayProtocols::HttpOnly)
    }
}

// Keep the CLI's explicit tcp:// reachability diagnostic separate from the
// public HTTP(S) relay boundary.
struct ConfiguredNetworkProbe;

impl NetcheckProbe for ConfiguredNetworkProbe {
    fn probe_relay<'a>(&'a self, url: &'a str) -> ProbeFuture<'a, RelayProbeOutcome> {
        network_relay_probe(url, RelayProtocols::IncludeTcp)
    }
}

// HostProbe delegates to a static NetworkProbe. Scope the shared pool and
// captive-portal signals to this diagnostic's future, not the process or an
// individual worker thread.
#[derive(Default)]
struct ProbeRunState {
    http_client: std::sync::OnceLock<Option<reqwest::Client>>,
    captive_portal_definite: std::sync::atomic::AtomicBool,
    portal_body_origins: std::sync::Mutex<std::collections::HashSet<String>>,
    cold_handshake_rtts: std::sync::Mutex<std::collections::HashMap<String, u64>>,
}

tokio::task_local! {
    static PROBE_RUN_STATE: ProbeRunState;
}

const PORTAL_BODY_SNIFF_LIMIT: usize = 8 * 1024;
const PORTAL_BODY_SNIFF_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptivePortalVerdict {
    None,
    Definite,
    SuspectedOnNoUdp,
}

fn record_captive_portal_definite() {
    let _ = PROBE_RUN_STATE.try_with(|state| {
        state
            .captive_portal_definite
            .store(true, std::sync::atomic::Ordering::Release);
    });
}

fn record_captive_portal_body_origin(origin: &url::Url) {
    let _ = PROBE_RUN_STATE.try_with(|state| {
        state
            .portal_body_origins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(origin.to_string());
    });
}

fn hosts_match(a: &url::Host<&str>, b: &url::Host<&str>) -> bool {
    match (a, b) {
        (url::Host::Domain(da), url::Host::Domain(db)) => da
            .trim_end_matches('.')
            .eq_ignore_ascii_case(db.trim_end_matches('.')),
        _ => a == b,
    }
}

fn is_cross_host_redirect(origin: &url::Url, location: &str) -> bool {
    let Ok(target) = origin.join(location) else {
        return false;
    };
    match (origin.host(), target.host()) {
        (Some(orig_host), Some(target_host)) => !hosts_match(&orig_host, &target_host),
        _ => false,
    }
}

fn classify_http_response_head(
    origin: &url::Url,
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
) -> CaptivePortalVerdict {
    if status == reqwest::StatusCode::NETWORK_AUTHENTICATION_REQUIRED {
        return CaptivePortalVerdict::Definite;
    }
    if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
        if let Some(location) = headers
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            && is_cross_host_redirect(origin, location)
        {
            return CaptivePortalVerdict::Definite;
        }
        return CaptivePortalVerdict::None;
    }
    if status == reqwest::StatusCode::OK && headers.contains_key("refresh") {
        return CaptivePortalVerdict::SuspectedOnNoUdp;
    }
    CaptivePortalVerdict::None
}

fn has_captive_portal_html_signature(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    if lower.contains("http-equiv=\"refresh\"")
        || lower.contains("http-equiv='refresh'")
        || lower.contains("http-equiv=refresh")
    {
        return true;
    }
    if lower.contains("window.location")
        || lower.contains("top.location")
        || lower.contains("self.location")
        || lower.contains("location.href")
        || lower.contains("location.replace(")
    {
        return true;
    }
    if lower.contains("captive portal")
        || lower.contains("captiveportal")
        || lower.contains("network authentication")
        || lower.contains("wifi login")
        || lower.contains("wi-fi login")
        || lower.contains("hotspot login")
        || lower.contains("portal login")
        || lower.contains("web authentication")
        || lower.contains("eportal")
        || lower.contains("drcom")
        || (lower.contains("<form")
            && (lower.contains("type=\"password\"")
                || lower.contains("type='password'")
                || lower.contains("type=password")
                || lower.contains("login")
                || lower.contains("auth")
                || lower.contains("portal")))
        || body.contains("校园网")
        || body.contains("上网认证")
        || body.contains("无线认证")
        || body.contains("门户认证")
        || body.contains("登录认证")
    {
        return true;
    }
    false
}

fn response_may_be_html(headers: &reqwest::header::HeaderMap) -> bool {
    match headers.get(reqwest::header::CONTENT_TYPE) {
        None => true,
        Some(value) => value.to_str().ok().is_some_and(|ct| {
            let ct = ct.to_ascii_lowercase();
            ct.contains("text/html") || ct.contains("application/xhtml+xml")
        }),
    }
}

async fn read_body_prefix(mut response: reqwest::Response, max_bytes: usize) -> String {
    let mut buf = Vec::with_capacity(max_bytes.min(4096));
    let _ = tokio::time::timeout(PORTAL_BODY_SNIFF_TIMEOUT, async {
        while buf.len() < max_bytes {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    let remaining = max_bytes - buf.len();
                    let take = chunk.len().min(remaining);
                    buf.extend_from_slice(&chunk[..take]);
                }
                Ok(None) | Err(_) => break,
            }
        }
    })
    .await;
    String::from_utf8_lossy(&buf).into_owned()
}

fn response_closes_connection(headers: &reqwest::header::HeaderMap) -> bool {
    headers
        .get(reqwest::header::CONNECTION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("close"))
}

async fn inspect_http_response(
    origin: &url::Url,
    response: reqwest::Response,
) -> CaptivePortalVerdict {
    let status = response.status();
    let keep_alive = !response_closes_connection(response.headers());
    let head_verdict = classify_http_response_head(origin, status, response.headers());
    if head_verdict != CaptivePortalVerdict::None {
        return head_verdict;
    }
    if status == reqwest::StatusCode::OK && response_may_be_html(response.headers()) {
        let body = read_body_prefix(response, PORTAL_BODY_SNIFF_LIMIT).await;
        if has_captive_portal_html_signature(&body) {
            return CaptivePortalVerdict::SuspectedOnNoUdp;
        }
    } else if keep_alive {
        // Drain small non-HTML bodies so reqwest returns the open TLS/TCP
        // connection to its keep-alive pool for warm 1-RTT calibration.
        let _ = read_body_prefix(response, PORTAL_BODY_SNIFF_LIMIT).await;
    }
    CaptivePortalVerdict::None
}

fn network_relay_probe(url: &str, protocols: RelayProtocols) -> ProbeFuture<'_, RelayProbeOutcome> {
    network_relay_probe_with_timeout(url, protocols, RELAY_PROBE_TIMEOUT)
}

fn network_relay_probe_with_timeout(
    url: &str,
    protocols: RelayProtocols,
    timeout: Duration,
) -> ProbeFuture<'_, RelayProbeOutcome> {
    Box::pin(probe_relay_with(
        url,
        protocols,
        timeout,
        connect_tcp_origin,
        || {
            let build = || {
                http_client(rustls::RootCertStore::from_iter(
                    webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
                ))
            };
            PROBE_RUN_STATE
                .try_with(|state| state.http_client.get_or_init(build).clone())
                .unwrap_or_else(|_| build())
        },
    ))
}

async fn probe_relay_with<F>(
    input: &str,
    protocols: RelayProtocols,
    timeout: Duration,
    connect_tcp: impl FnOnce(url::Url) -> F,
    client: impl FnOnce() -> Option<reqwest::Client>,
) -> RelayProbeOutcome
where
    F: Future<Output = io::Result<()>>,
{
    use RelayProbeOutcome::*;
    let Some((origin, _)) = public_origin(input) else {
        return NotProbed;
    };
    let probe = async {
        if origin.scheme() == "tcp" {
            if matches!(protocols, RelayProtocols::HttpOnly) {
                return NotProbed;
            }
            let start = Instant::now();
            if let Err(error) = connect_tcp(origin).await {
                return if error.kind() == io::ErrorKind::TimedOut {
                    TimedOut
                } else {
                    Unreachable
                };
            }
            Reachable {
                rtt_ms: start.elapsed().as_millis() as u64,
            }
        } else {
            let Some(client) = client() else {
                return NotProbed;
            };
            let start = Instant::now();
            let response = match client.get(origin.clone()).send().await {
                Ok(response) => response,
                Err(error) => {
                    return if error.is_timeout() {
                        TimedOut
                    } else {
                        Unreachable
                    };
                }
            };
            let cold_rtt_ms = start.elapsed().as_millis() as u64;
            let _ = PROBE_RUN_STATE.try_with(|state| {
                if let Ok(mut map) = state.cold_handshake_rtts.lock() {
                    map.entry(origin.to_string()).or_insert(cold_rtt_ms);
                }
            });
            let allow_warm_calibration = !response_closes_connection(response.headers());
            match inspect_http_response(&origin, response).await {
                CaptivePortalVerdict::Definite => {
                    record_captive_portal_definite();
                    return Unreachable;
                }
                CaptivePortalVerdict::SuspectedOnNoUdp => {
                    record_captive_portal_body_origin(&origin);
                }
                CaptivePortalVerdict::None => {}
            }
            let mut rtt_ms = cold_rtt_ms;
            if allow_warm_calibration {
                let warm_start = Instant::now();
                if let Ok(Ok(_)) = tokio::time::timeout(
                    WARM_RTT_CALIBRATION_TIMEOUT,
                    client.head(origin.clone()).send(),
                )
                .await
                {
                    let warm_rtt_ms = warm_start.elapsed().as_millis() as u64;
                    rtt_ms = rtt_ms.min(warm_rtt_ms);
                }
            }
            Reachable { rtt_ms }
        }
    };
    tokio::time::timeout(timeout, probe)
        .await
        .unwrap_or(TimedOut)
}

fn http_client(roots: rustls::RootCertStore) -> Option<reqwest::Client> {
    // HTTP reachability only, not a MioCube handshake. Keep TLS 1.2 support.
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .ok()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .tls_sslkeylogfile(false)
        .tls_backend_preconfigured(tls)
        .build()
        .ok()
}

async fn connect_tcp_origin(origin: url::Url) -> io::Result<()> {
    let port = origin.port().ok_or(io::ErrorKind::InvalidInput)?;
    // URL host strings include brackets for IPv6, unlike a TCP socket address.
    match origin.host().ok_or(io::ErrorKind::InvalidInput)? {
        url::Host::Ipv4(ip) => tokio::net::TcpStream::connect((ip, port)).await,
        url::Host::Ipv6(ip) => tokio::net::TcpStream::connect((ip, port)).await,
        url::Host::Domain(host) => tokio::net::TcpStream::connect((host, port)).await,
    }?;
    Ok(())
}

pub struct NetcheckConfig {
    /// Overall deadline, capped at five minutes.
    pub timeout: Duration,
    /// Only public origins are retained or sent, never userinfo/path/query.
    pub relay_urls: Vec<String>,
    pub probe: Arc<dyn NetcheckProbe>,
}

impl Default for NetcheckConfig {
    fn default() -> Self {
        Self {
            timeout: RELAY_PROBE_TIMEOUT,
            relay_urls: Vec::new(),
            probe: Arc::new(ConfiguredNetworkProbe),
        }
    }
}

fn public_origin(input: &str) -> Option<(url::Url, String)> {
    let mut url = url::Url::parse(input).ok()?;
    match url.scheme() {
        "http" | "https" => {}
        // The existing connect-only diagnostic takes an explicit TCP port.
        "tcp" if url.port().is_some() => {}
        _ => return None,
    }
    let host = url.host_str()?.to_owned();
    url.set_username("").ok()?;
    url.set_password(None).ok()?;
    url.set_path("");
    url.set_query(None);
    url.set_fragment(None);
    Some((url, host))
}

fn local_ip_availability(state: &netwatch::interfaces::State) -> (bool, bool) {
    let addrs = state.physical_regular_ips();
    (
        addrs.iter().any(|ip| ip.is_ipv4()),
        addrs.iter().any(|ip| ip.is_ipv6()),
    )
}

enum Event {
    Local(bool, bool),
    Nat(NatObservation),
    Mapping(PortMappingSummary),
    Relay,
}

pub async fn run_netcheck(config: NetcheckConfig) -> NetcheckReport {
    PROBE_RUN_STATE
        .scope(ProbeRunState::default(), run_probes(config))
        .await
}

async fn run_probes(config: NetcheckConfig) -> NetcheckReport {
    let captured_at_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64;
    let deadline = tokio::time::Instant::now() + config.timeout.min(Duration::from_secs(300));
    let mut relays: Vec<_> = config
        .relay_urls
        .iter()
        .map(|raw| {
            let (url, name) = public_origin(raw)
                .map(|(url, host)| (url.to_string(), host))
                .unwrap_or_default();
            RelayLatencyEntry {
                name,
                url,
                probe: RelayProbeOutcome::NotProbed,
                preferred: false,
            }
        })
        .collect();
    let mut origins = std::collections::HashMap::<&str, usize>::new();
    let mut groups = Vec::<(String, Vec<usize>, RelayProbeOutcome)>::new();
    for (index, relay) in relays.iter().enumerate() {
        if !relay.url.is_empty() {
            let group = *origins.entry(&relay.url).or_insert_with(|| {
                groups.push((relay.url.clone(), Vec::new(), RelayProbeOutcome::NotProbed));
                groups.len() - 1
            });
            groups[group].1.push(index);
        }
    }
    let mut jobs: FuturesUnordered<ProbeFuture<'_, Event>> = FuturesUnordered::new();
    jobs.push(Box::pin(async {
        let state = netwatch::interfaces::State::new().await;
        let (v4, v6) = local_ip_availability(&state);
        Event::Local(v4, v6)
    }));
    jobs.push(Box::pin(async {
        Event::Nat(config.probe.observe_nat().await)
    }));
    jobs.push(Box::pin(async {
        Event::Mapping(config.probe.probe_port_mapping().await)
    }));
    let mut probes = groups.iter_mut().map(|(url, _, outcome)| {
        let probe = &config.probe;
        Box::pin(async move {
            // Merely joining the concurrent window is not a measurement.
            // If the overall timer drops this future mid-probe, retain TimedOut.
            if tokio::time::Instant::now() < deadline {
                *outcome = RelayProbeOutcome::TimedOut;
                *outcome = probe.probe_relay(url).await;
            }
            Event::Relay
        }) as ProbeFuture<'_, Event>
    });
    jobs.extend(probes.by_ref().take(4));
    let mut nat = NatObservation::default();
    let mut mapping = PortMappingSummary::default();
    let mut local = (None, None);
    loop {
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => break,
            event = jobs.next() => match event {
                Some(Event::Local(v4, v6)) => local = (Some(v4), Some(v6)),
                Some(Event::Nat(value)) => nat = value,
                Some(Event::Mapping(value)) => mapping = value,
                Some(Event::Relay) => {
                    if let Some(next) = probes.next() {
                        jobs.push(next);
                    }
                },
                None => break,
            }
        }
    }
    drop(jobs);
    let udp_available = nat.ipv4.is_some() || nat.ipv6.is_some();
    let (captive_portal_definite, portal_body_origins) = PROBE_RUN_STATE
        .try_with(|state| {
            let definite = state
                .captive_portal_definite
                .load(std::sync::atomic::Ordering::Acquire);
            let origins = state
                .portal_body_origins
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            (definite, origins)
        })
        .unwrap_or_default();
    let mut captive_portal_from_relays = captive_portal_definite;
    for (origin, indices, outcome) in groups {
        let outcome = if !udp_available
            && matches!(outcome, RelayProbeOutcome::Reachable { .. })
            && portal_body_origins.contains(&origin)
        {
            captive_portal_from_relays = true;
            RelayProbeOutcome::Unreachable
        } else {
            outcome
        };
        for index in indices {
            relays[index].probe = outcome;
        }
    }
    relays.sort_by_key(|r| (r.probe.rtt_ms().is_none(), r.probe.rtt_ms()));
    if let Some(first) = relays.first_mut().filter(|r| r.probe.rtt_ms().is_some()) {
        first.preferred = true;
    }
    let preferred_relay = relays.iter().find(|r| r.preferred).map(|r| r.name.clone());
    let code = match (
        udp_available,
        nat.mapping_varies_by_dest_ip,
        preferred_relay.is_some(),
    ) {
        (true, Some(true), true) => NetcheckSummaryCode::SymmetricNatRelayFallback,
        (true, Some(true), false) => NetcheckSummaryCode::UdpRestricted,
        (true, _, _) => NetcheckSummaryCode::DirectReady,
        (false, _, true) => NetcheckSummaryCode::RelayOnly,
        (false, _, false) => NetcheckSummaryCode::Offline,
    };
    let captive_portal_suspected = if captive_portal_from_relays {
        Some(true)
    } else {
        nat.captive_portal_suspected
    };
    NetcheckReport {
        captured_at_unix_ms,
        udp_available,
        local_ipv4: local.0,
        local_ipv6: local.1,
        ipv4: nat.ipv4,
        ipv6: nat.ipv6,
        mapping_varies_by_dest_ip: nat.mapping_varies_by_dest_ip,
        hairpinning: nat.hairpinning,
        port_mapping: mapping,
        preferred_relay,
        relays,
        captive_portal_suspected,
        summary_zh: summary(code).into(),
        summary_code: code,
        diagnostics_redacted: true,
    }
    .sanitized()
}

/// Netcheck reports evidence from the running endpoint rather than treating a
/// successful local socket bind as proof of externally reachable UDP.
struct HostProbe {
    observation: NatObservation,
    endpoint: Option<RestrictedEndpoint>,
    connected_relay_origins: std::collections::HashSet<String>,
    relay_probe_timeout: Duration,
    cold_handshake_rtts: Arc<std::sync::Mutex<std::collections::HashMap<String, u64>>>,
}

impl HostProbe {
    fn is_connected_origin(&self, url: &str) -> bool {
        let Some((origin, _)) = public_origin(url) else {
            return false;
        };
        let key = origin.to_string();
        if self.connected_relay_origins.contains(&key) {
            return true;
        }
        let Some(endpoint) = &self.endpoint else {
            return false;
        };
        if endpoint.home_relay_status().get().iter().any(|status| {
            status.is_connected()
                && public_origin(status.url().as_str())
                    .is_some_and(|(o, _)| o.as_str() == key.as_str())
        }) {
            return true;
        }
        endpoint.relay_statuses().get().values().any(|status| {
            status.is_connected()
                && public_origin(status.url().as_str())
                    .is_some_and(|(o, _)| o.as_str() == key.as_str())
        })
    }

    async fn probe_connected_relay_qad(&self, url: &str) -> Option<u64> {
        let endpoint = self.endpoint.as_ref()?;
        let relay_url: iroh::RelayUrl = url.parse().ok()?;
        let bound = endpoint.bound_sockets();
        let family = if bound.iter().any(|addr| addr.is_ipv4()) {
            iroh::endpoint::ObservationFamily::Ipv4
        } else if bound.iter().any(|addr| addr.is_ipv6()) {
            iroh::endpoint::ObservationFamily::Ipv6
        } else {
            return None;
        };
        let qad_map = iroh::RelayMap::from_iter([iroh::RelayConfig::from(relay_url)]);
        let start = Instant::now();
        let deadline = tokio::time::Instant::now() + CONNECTED_RELAY_QAD_TIMEOUT;
        let seq = endpoint
            .observe_udp_mapping_round_for_family_until(&qad_map, &[], family, deadline)
            .await
            .ok()?;
        if seq.samples.is_empty() {
            return None;
        }
        Some(start.elapsed().as_millis() as u64)
    }

    async fn probe_connected_relay_tcp_rtt(&self, url: &str) -> Option<u64> {
        let (origin, _) = public_origin(url)?;
        let port = origin.port_or_known_default()?;
        let host = origin.host()?.to_owned();
        let start = Instant::now();
        let connect = async move {
            match host {
                url::Host::Ipv4(ip) => tokio::net::TcpStream::connect((ip, port)).await,
                url::Host::Ipv6(ip) => tokio::net::TcpStream::connect((ip, port)).await,
                url::Host::Domain(domain) => tokio::net::TcpStream::connect((domain, port)).await,
            }
        };
        tokio::time::timeout(Duration::from_secs(2), connect)
            .await
            .ok()?
            .ok()?;
        Some(start.elapsed().as_millis() as u64)
    }
}

impl NetcheckProbe for HostProbe {
    fn observe_nat(&self) -> ProbeFuture<'_, NatObservation> {
        Box::pin(async { self.observation.clone() })
    }

    fn probe_relay<'a>(&'a self, url: &'a str) -> ProbeFuture<'a, RelayProbeOutcome> {
        Box::pin(async move {
            let connected = self.is_connected_origin(url);
            if connected && let Some(rtt_ms) = self.probe_connected_relay_qad(url).await {
                return RelayProbeOutcome::Reachable { rtt_ms };
            }
            let outcome = network_relay_probe_with_timeout(
                url,
                RelayProtocols::HttpOnly,
                self.relay_probe_timeout,
            )
            .await;
            if let Some((origin, _)) = public_origin(url) {
                let recorded = PROBE_RUN_STATE
                    .try_with(|state| {
                        state
                            .cold_handshake_rtts
                            .lock()
                            .ok()
                            .and_then(|map| map.get(origin.as_str()).copied())
                    })
                    .ok()
                    .flatten();
                if let Some(cold_ms) = recorded
                    && let Ok(mut out) = self.cold_handshake_rtts.lock()
                {
                    out.entry(origin.to_string()).or_insert(cold_ms);
                }
            }
            if matches!(
                outcome,
                RelayProbeOutcome::TimedOut | RelayProbeOutcome::Unreachable
            ) && connected
            {
                let portal_definite = PROBE_RUN_STATE
                    .try_with(|state| {
                        state
                            .captive_portal_definite
                            .load(std::sync::atomic::Ordering::Acquire)
                    })
                    .unwrap_or(false);
                if !portal_definite
                    && let Some(rtt_ms) = self.probe_connected_relay_tcp_rtt(url).await
                {
                    return RelayProbeOutcome::Reachable { rtt_ms };
                }
            }
            outcome
        })
    }
}

fn collect_connected_relay_origins(
    endpoint: &RestrictedEndpoint,
) -> std::collections::HashSet<String> {
    let mut connected = std::collections::HashSet::new();
    for status in endpoint.home_relay_status().get() {
        if status.is_connected()
            && let Some((origin, _)) = public_origin(status.url().as_str())
        {
            connected.insert(origin.to_string());
        }
    }
    for status in endpoint.relay_statuses().get().values() {
        if status.is_connected()
            && let Some((origin, _)) = public_origin(status.url().as_str())
        {
            connected.insert(origin.to_string());
        }
    }
    connected
}

pub(crate) fn redact_socket_addr(addr: SocketAddr, redact_addresses: bool) -> SocketAddr {
    if !redact_addresses {
        return addr;
    }
    match addr.ip() {
        std::net::IpAddr::V4(ip) => {
            let [a, b, _, _] = ip.octets();
            SocketAddr::from(([a, b, 0, 0], 0))
        }
        std::net::IpAddr::V6(ip) => {
            let [a, b, c, _, _, _, _, _] = ip.segments();
            SocketAddr::from(([a, b, c, 0, 0, 0, 0, 0], 0))
        }
    }
}

pub(crate) fn merge_observation_records(
    observation: &mut NatObservation,
    records: &[crate::https_observation::RecordedObservationSample],
) {
    let mut v4_mapping_samples = Vec::new();
    let mut v6_mapping_samples = Vec::new();
    let now = Instant::now();
    for record in records {
        let sample = &record.sample;
        if !sample.protocol.is_udp() {
            continue;
        }
        if observation.ipv4.is_none() && sample.observed_addr.is_ipv4() {
            observation.ipv4 = Some(ObservedEndpoint {
                address: sample.observed_addr,
                mapping_varies_by_dest_ip: None,
            });
        }
        if observation.ipv6.is_none() && sample.observed_addr.is_ipv6() {
            observation.ipv6 = Some(ObservedEndpoint {
                address: sample.observed_addr,
                mapping_varies_by_dest_ip: None,
            });
        }
        let mapping_sample = crate::nat_mapping::MappingSample {
            observer: sample.remote_observer.to_string(),
            destination: sample.remote_observer,
            mapped: sample.observed_addr,
            observed_at: now,
        };
        if sample.observed_addr.is_ipv4() {
            v4_mapping_samples.push(mapping_sample);
        } else {
            v6_mapping_samples.push(mapping_sample);
        }
    }
    if observation.mapping_varies_by_dest_ip.is_none() {
        observation.mapping_varies_by_dest_ip = mapping_varies_by_dest_ip(&v4_mapping_samples)
            .or_else(|| mapping_varies_by_dest_ip(&v6_mapping_samples));
    }
}

pub(crate) fn records_to_https_observation_dtos(
    records: &[crate::https_observation::RecordedObservationSample],
    redact_addresses: bool,
) -> Vec<miocube_types::host_ipc::LocalApiHttpsObservationDto> {
    records
        .iter()
        .filter(|record| {
            record.kind == miocube_types::network_policy::ObservationTransportKind::HttpsObserve
        })
        .map(|record| miocube_types::host_ipc::LocalApiHttpsObservationDto {
            url: record.url.clone(),
            protocol: record.sample.protocol.as_str().to_owned(),
            address: redact_socket_addr(record.sample.observed_addr, redact_addresses),
        })
        .collect()
}

/// Capture host endpoint evidence and return the masked companion report.
pub async fn run_host_netcheck(
    client: Option<&crate::native_client::NativeClient>,
) -> miocube_types::host_ipc::NetcheckReport {
    build_host_netcheck(client, true).await
}

pub(crate) async fn build_host_netcheck(
    client: Option<&crate::native_client::NativeClient>,
    redact_addresses: bool,
) -> miocube_types::host_ipc::NetcheckReport {
    use miocube_types::host_ipc::{
        LocalApiNetcheckDto, LocalApiNetcheckSummary, LocalApiObservedEndpointDto,
        LocalApiRelayLatencyDto,
    };

    let (config, observation, endpoint, connected_relay_origins, observation_records) = match client
    {
        Some(client) => {
            let runtime = client.runtime();
            let config = Some(runtime.resources.config().clone());
            let endpoint = runtime.resources.endpoint().clone();
            let connected_relay_origins = collect_connected_relay_origins(&endpoint);
            let mut observation = NatObservation::from_endpoint(&endpoint);

            // Always consult policy.observation (never gate behind
            // `ipv4.is_none() && ipv6.is_none()`): reuse fresh cached records
            // when they already cover all bound families, otherwise run a live
            // table-ordered dual-stack observation so IPv6 and `https_observations`
            // are populated even when IPv4 already succeeded (MIO-83 / P8).
            let bound_sockets = endpoint.bound_sockets();
            let has_bound_v4 = bound_sockets.iter().any(|addr| addr.is_ipv4());
            let has_bound_v6 = bound_sockets.iter().any(|addr| addr.is_ipv6());
            let cached = runtime
                .network_policy
                .cached_observation_records(OBSERVATION_CACHE_MAX_AGE);
            let cached_covers_bound = cached.as_ref().is_some_and(|recs| {
                let has_v4 = observation.ipv4.is_some()
                    || recs
                        .iter()
                        .any(|r| r.sample.protocol.is_udp() && r.sample.observed_addr.is_ipv4());
                let has_v6 = observation.ipv6.is_some()
                    || recs
                        .iter()
                        .any(|r| r.sample.protocol.is_udp() && r.sample.observed_addr.is_ipv6());
                !recs.is_empty() && (!has_bound_v4 || has_v4) && (!has_bound_v6 || has_v6)
            });
            let records = if cached_covers_bound {
                cached.unwrap_or_default()
            } else {
                let live = runtime
                    .network_policy
                    .run_policy_observation_records_on_endpoint(&endpoint)
                    .await;
                if live.is_empty() {
                    cached.unwrap_or_default()
                } else {
                    live
                }
            };
            if !records.is_empty() {
                merge_observation_records(&mut observation, &records);
            }
            (
                config,
                observation,
                Some(endpoint),
                connected_relay_origins,
                records,
            )
        }
        None => (
            None,
            NatObservation::default(),
            None,
            std::collections::HashSet::new(),
            Vec::new(),
        ),
    };
    let mut relay_urls: Vec<String> = config
        .and_then(|config| {
            config
                .relay_map(crate::resources::ResourceUse::DataRelay)
                .ok()
        })
        .map(|relays| {
            relays
                .urls::<Vec<_>>()
                .into_iter()
                .map(|url| url.to_string())
                .collect()
        })
        .unwrap_or_default();
    // Probe currently connected relays first so active home/data relays never
    // stall behind disconnected relays in the 4-slot concurrent probe window.
    if !connected_relay_origins.is_empty() {
        let mut connected_first = Vec::with_capacity(relay_urls.len());
        let mut others = Vec::with_capacity(relay_urls.len());
        for raw in relay_urls {
            let is_conn = public_origin(&raw)
                .is_some_and(|(origin, _)| connected_relay_origins.contains(origin.as_str()));
            if is_conn {
                connected_first.push(raw);
            } else {
                others.push(raw);
            }
        }
        connected_first.extend(others);
        relay_urls = connected_first;
    }
    let cold_handshake_rtts =
        Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let host_probe = Arc::new(HostProbe {
        observation,
        endpoint,
        connected_relay_origins,
        relay_probe_timeout: HOST_RELAY_PROBE_TIMEOUT,
        cold_handshake_rtts: Arc::clone(&cold_handshake_rtts),
    });
    let report = run_netcheck(NetcheckConfig {
        timeout: HOST_NETCHECK_TIMEOUT,
        relay_urls,
        probe: host_probe.clone(),
    })
    .await;
    fn endpoint_dto(
        mut value: ObservedEndpoint,
        redact_addresses: bool,
    ) -> LocalApiObservedEndpointDto {
        value.address = redact_socket_addr(value.address, redact_addresses);
        LocalApiObservedEndpointDto {
            address: value.address,
            mapping_varies_by_dest_ip: value.mapping_varies_by_dest_ip,
        }
    }
    let https_observations =
        records_to_https_observation_dtos(&observation_records, redact_addresses);
    LocalApiNetcheckDto {
        captured_at_unix_ms: report.captured_at_unix_ms,
        udp_available: report.udp_available,
        local_ipv4: report.local_ipv4,
        local_ipv6: report.local_ipv6,
        ipv4: report
            .ipv4
            .map(|value| endpoint_dto(value, redact_addresses)),
        ipv6: report
            .ipv6
            .map(|value| endpoint_dto(value, redact_addresses)),
        mapping_varies_by_dest_ip: report.mapping_varies_by_dest_ip,
        hairpinning: report.hairpinning,
        upnp: report.port_mapping.upnp,
        nat_pmp: report.port_mapping.nat_pmp,
        pcp: report.port_mapping.pcp,
        preferred_relay: report.preferred_relay,
        relays: {
            let cold_map = cold_handshake_rtts
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            report
                .relays
                .into_iter()
                .map(|relay| {
                    let session_active = host_probe.is_connected_origin(&relay.url);
                    let cold_handshake_rtt_ms = public_origin(&relay.url)
                        .and_then(|(origin, _)| cold_map.get(origin.as_str()).copied());
                    LocalApiRelayLatencyDto {
                        name: relay.name,
                        url: relay.url,
                        probe: relay.probe,
                        preferred: relay.preferred,
                        session_active,
                        cold_handshake_rtt_ms,
                    }
                })
                .collect()
        },
        https_observations,
        captive_portal_suspected: report.captive_portal_suspected,
        summary_zh: report.summary_zh,
        summary_code: match report.summary_code {
            NetcheckSummaryCode::DirectReady => LocalApiNetcheckSummary::DirectReady,
            NetcheckSummaryCode::SymmetricNatRelayFallback => {
                LocalApiNetcheckSummary::SymmetricNatRelayFallback
            }
            NetcheckSummaryCode::RelayOnly => LocalApiNetcheckSummary::RelayOnly,
            NetcheckSummaryCode::UdpRestricted => LocalApiNetcheckSummary::UdpRestricted,
            NetcheckSummaryCode::Offline => LocalApiNetcheckSummary::Offline,
        },
        diagnostics_redacted: report.diagnostics_redacted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn only_fresh_observations_supply_addresses_and_an_aggregate_mapping() {
        let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .clear_relay_transports()
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .clear_ip_transports()
            .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .bind()
            .await
            .unwrap();
        let v4 = "203.0.113.1:1234".parse().unwrap();
        let v6 = "[2001:db8::1]:4321".parse().unwrap();
        let observed_at = Instant::now();
        let snapshot = |valid_until| UdpObservation::Fresh {
            addresses: vec![v6, v4],
            observed_at,
            valid_until,
            mapping_varies_by_dest: Some(true),
            validity: endpoint.udp_observation_generation(),
        };
        let fresh = NatObservation::from_snapshot(&snapshot(observed_at + Duration::from_secs(40)));
        let ipv4 = fresh.ipv4.unwrap();
        let ipv6 = fresh.ipv6.unwrap();
        assert_eq!(ipv4.address, v4);
        assert_eq!(ipv6.address, v6);
        assert_eq!(fresh.mapping_varies_by_dest_ip, Some(true));
        assert_eq!(ipv4.mapping_varies_by_dest_ip, None);
        assert_eq!(ipv6.mapping_varies_by_dest_ip, None);

        let expired = NatObservation::from_snapshot(&snapshot(observed_at));
        let report = run_netcheck(config(expired, false)).await;
        assert!(!report.udp_available);
        assert_eq!(report.ipv4, None);
        assert_eq!(report.ipv6, None);
        assert_eq!(report.mapping_varies_by_dest_ip, None);
        assert!(report.format_human().contains("映射随目标变化:  未知"));

        for unavailable in [
            UdpObservation::Disabled,
            UdpObservation::Pending,
            UdpObservation::Failed(iroh::endpoint::UdpObservationFailure::NetworkChanged),
        ] {
            let unknown = NatObservation::from_snapshot(&unavailable);
            assert_eq!(unknown.ipv4, None);
            assert_eq!(unknown.ipv6, None);
            assert_eq!(unknown.mapping_varies_by_dest_ip, None);
        }
        endpoint.close().await;
    }

    struct MockProbe {
        nat: NatObservation,
        hang: bool,
    }

    impl NetcheckProbe for MockProbe {
        fn observe_nat(&self) -> ProbeFuture<'_, NatObservation> {
            Box::pin(async { self.nat.clone() })
        }
        fn probe_relay<'a>(&'a self, url: &'a str) -> ProbeFuture<'a, RelayProbeOutcome> {
            Box::pin(async move {
                if self.hang && url.contains("slow.example") {
                    return std::future::pending().await;
                }
                if url.contains("fast.example") {
                    RelayProbeOutcome::Reachable { rtt_ms: 12 }
                } else if url.contains("middle.example") {
                    RelayProbeOutcome::Reachable { rtt_ms: 35 }
                } else {
                    RelayProbeOutcome::Unreachable
                }
            })
        }
    }

    fn config(nat: NatObservation, hang: bool) -> NetcheckConfig {
        NetcheckConfig {
            timeout: Duration::from_millis(50),
            relay_urls: vec![
                "https://slow.example".into(),
                "https://middle.example".into(),
                "https://fast.example".into(),
            ],
            probe: Arc::new(MockProbe { nat, hang }),
        }
    }

    #[tokio::test]
    async fn duplicate_origins_share_a_probe_but_keep_their_rows() {
        struct Count(std::sync::atomic::AtomicUsize);
        impl NetcheckProbe for Count {
            fn probe_relay<'a>(&'a self, url: &'a str) -> ProbeFuture<'a, RelayProbeOutcome> {
                assert_eq!(url, "https://example.com/");
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Box::pin(async { RelayProbeOutcome::Reachable { rtt_ms: 12 } })
            }
        }
        let probe = Arc::new(Count(Default::default()));
        let report = run_netcheck(NetcheckConfig {
            relay_urls: vec![
                "https://example.com/a".into(),
                "https://EXAMPLE.com:443/b".into(),
            ],
            probe: probe.clone(),
            ..Default::default()
        })
        .await;
        assert_eq!(probe.0.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(report.relays.len(), 2);
        assert!(
            report
                .relays
                .iter()
                .all(|row| row.probe.rtt_ms() == Some(12))
        );
    }

    #[tokio::test]
    async fn only_started_origins_time_out_and_completion_refills_the_window() {
        struct Window {
            complete_first: bool,
            calls: std::sync::atomic::AtomicUsize,
        }
        impl NetcheckProbe for Window {
            fn probe_relay<'a>(&'a self, url: &'a str) -> ProbeFuture<'a, RelayProbeOutcome> {
                self.calls
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Box::pin(async move {
                    match url {
                        "https://r1.example/" if self.complete_first => {
                            RelayProbeOutcome::Unreachable
                        }
                        "https://r5.example/" => RelayProbeOutcome::Reachable { rtt_ms: 0 },
                        _ => std::future::pending().await,
                    }
                })
            }
        }
        for complete_first in [false, true] {
            let probe = Arc::new(Window {
                complete_first,
                calls: Default::default(),
            });
            let report = run_netcheck(NetcheckConfig {
                timeout: Duration::from_millis(50),
                relay_urls: (1..=5).map(|i| format!("https://r{i}.example")).collect(),
                probe: probe.clone(),
            })
            .await;
            let calls = probe.calls.load(std::sync::atomic::Ordering::Relaxed);
            if complete_first {
                assert_eq!(calls, 5);
                assert_eq!(report.preferred_relay.as_deref(), Some("r5.example"));
                assert_eq!(report.relays[0].probe.rtt_ms(), Some(0));
                assert_eq!(report.relays[1].probe, RelayProbeOutcome::Unreachable);
            } else {
                assert_eq!(calls, 4);
                assert!(report.preferred_relay.is_none());
                assert!(
                    report.relays[..4]
                        .iter()
                        .all(|r| r.probe == RelayProbeOutcome::TimedOut)
                );
                assert_eq!(report.relays[4].probe, RelayProbeOutcome::NotProbed);
                assert!(report.format_human().contains("r5.example: 未探测"));
                assert!(report.to_sanitized_json().contains("not_probed"));
            }
        }
    }

    #[tokio::test]
    async fn relay_sorting_and_partial_timeout() {
        let report = run_netcheck(config(NatObservation::default(), true)).await;
        assert_eq!(report.summary_code, NetcheckSummaryCode::RelayOnly);
        assert_eq!(
            report
                .relays
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            vec!["fast.example", "middle.example", "slow.example"]
        );
        assert_eq!(report.preferred_relay.as_deref(), Some("fast.example"));
        assert!(report.relays[0].preferred);
        assert_eq!(report.relays[0].probe.rtt_ms(), Some(12));
        assert_eq!(report.relays[2].probe, RelayProbeOutcome::TimedOut);
    }

    #[tokio::test]
    async fn symmetric_nat_uses_relay_fallback() {
        let nat = NatObservation {
            ipv4: Some(ObservedEndpoint {
                address: "203.0.113.1:1234".parse().unwrap(),
                mapping_varies_by_dest_ip: Some(true),
            }),
            mapping_varies_by_dest_ip: Some(true),
            ..Default::default()
        };
        let report = run_netcheck(config(nat, false)).await;
        assert_eq!(
            report.summary_code,
            NetcheckSummaryCode::SymmetricNatRelayFallback
        );
        assert!(report.udp_available);
    }

    #[test]
    fn mapping_samples_require_distinct_destination_ips() {
        let now = Instant::now();
        let sample = |destination: &str, mapped: &str| crate::nat_mapping::MappingSample {
            observer: "observer".into(),
            destination: destination.parse().unwrap(),
            mapped: mapped.parse().unwrap(),
            observed_at: now,
        };
        let a = sample("192.0.2.1:1", "203.0.113.1:10");
        let same_ip = sample("192.0.2.1:2", "203.0.113.1:11");
        let other_ip = sample("192.0.2.2:1", "203.0.113.1:11");
        assert_eq!(mapping_varies_by_dest_ip(&[a.clone(), same_ip]), None);
        assert_eq!(mapping_varies_by_dest_ip(&[a, other_ip]), Some(true));
    }

    #[tokio::test]
    async fn json_and_human_output_strip_credentials_and_roundtrip() {
        let mut cfg = config(NatObservation::default(), false);
        cfg.relay_urls =
            vec!["https://user:password@fast.example/private-token?token=secret#precode".into()];
        let mut report = run_netcheck(cfg).await;
        report.summary_zh = "private-key".into();
        report.relays[0].name = "secret-label".into();
        report.relays[0].url =
            "https://user:password@fast.example/private-token?token=secret#precode".into();
        let json = report.to_sanitized_json();
        let human = report.format_human();
        for secret in [
            "user",
            "password",
            "private-token",
            "secret",
            "precode",
            "private-key",
        ] {
            assert!(!json.contains(secret));
            assert!(!human.contains(secret));
        }
        let decoded: NetcheckReport = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.to_sanitized_json(), json);
        assert_eq!(decoded.relays[0].url, "https://fast.example/");
        assert!(human.contains("fast.example"));
        assert!(human.contains("12 ms"));
        assert!(decoded.diagnostics_redacted);
    }

    #[tokio::test]
    async fn overall_timeout_returns_when_probes_do_not_finish() {
        let mut cfg = config(NatObservation::default(), true);
        cfg.relay_urls = vec!["https://slow.example".into()];
        cfg.timeout = Duration::from_millis(20);
        let report = tokio::time::timeout(Duration::from_secs(1), run_netcheck(cfg))
            .await
            .unwrap();
        assert_eq!(report.summary_code, NetcheckSummaryCode::Offline);
        assert_eq!(report.relays[0].probe, RelayProbeOutcome::TimedOut);
    }

    async fn assert_origin_request(stream: impl AsyncRead + AsyncWrite + Unpin) {
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        assert_eq!(line, "GET / HTTP/1.1\r\n");
        loop {
            line.clear();
            assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            assert!(!line.to_ascii_lowercase().starts_with("authorization:"));
        }
        stream
            .get_mut()
            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        stream.get_mut().shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn direct_probe_sends_only_the_http_origin() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://user:secret@{}/secret?token=1#private",
            listener.local_addr().unwrap()
        );
        let serve = async {
            let (socket, _) = listener.accept().await.unwrap();
            assert_origin_request(socket).await;
        };
        let (served, latency) = tokio::join!(
            tokio::time::timeout(RELAY_PROBE_TIMEOUT, serve),
            NetworkProbe.probe_relay(&url),
        );
        served.unwrap();
        assert!(latency.rtt_ms().is_some());
        for invalid in [
            format!("tcp://{}", listener.local_addr().unwrap()),
            "ftp://127.0.0.1/secret".into(),
            "https://".into(),
        ] {
            assert_eq!(
                NetworkProbe.probe_relay(&invalid).await,
                RelayProbeOutcome::NotProbed
            );
        }
    }

    #[tokio::test]
    async fn https_probe_sends_no_credentials_or_private_request_target() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "https://user:secret@{}/secret?token=1#private",
            listener.local_addr().unwrap()
        );
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert.cert.der().clone()).unwrap();
        let server = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
        )
        .unwrap();
        let serve = async {
            let (socket, _) = listener.accept().await.unwrap();
            let tls = tokio_rustls::TlsAcceptor::from(Arc::new(server));
            assert_origin_request(tls.accept(socket).await.unwrap()).await;
        };
        // Exercise the same probe path with only the test listener's root trusted.
        let (served, latency) = tokio::join!(
            tokio::time::timeout(RELAY_PROBE_TIMEOUT, serve),
            probe_relay_with(
                &url,
                RelayProtocols::HttpOnly,
                RELAY_PROBE_TIMEOUT,
                connect_tcp_origin,
                || http_client(roots),
            ),
        );
        served.unwrap();
        assert!(latency.rtt_ms().is_some());
    }

    #[tokio::test]
    async fn stalled_tcp_connect_is_cancelled_at_the_probe_deadline() {
        let connect_started = std::cell::Cell::new(false);
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            probe_relay_with(
                "tcp://user:secret@127.0.0.1:2345/secret?token=1#private",
                RelayProtocols::IncludeTcp,
                Duration::from_millis(20),
                |origin| {
                    connect_started.set(true);
                    assert_eq!(origin.as_str(), "tcp://127.0.0.1:2345");
                    std::future::pending::<io::Result<()>>()
                },
                || panic!("TCP probes do not use TLS roots"),
            ),
        )
        .await
        .expect("the probe must finish without the outer timeout");
        assert!(connect_started.get());
        assert_eq!(result, RelayProbeOutcome::TimedOut);
    }

    #[tokio::test]
    async fn real_tcp_probe_uses_loopback() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("tcp://{}", listener.local_addr().unwrap());
        let cfg = NetcheckConfig {
            timeout: Duration::from_secs(1),
            relay_urls: vec![url],
            ..Default::default()
        };
        let report = run_netcheck(cfg).await;
        assert!(report.relays[0].probe.rtt_ms().is_some());
        assert!(report.relays[0].preferred);
    }

    async fn serve_http_once(listener: &tokio::net::TcpListener, response: &[u8]) {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        let mut line = String::new();
        loop {
            line.clear();
            if stream.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                break;
            }
        }
        stream.get_mut().write_all(response).await.unwrap();
        stream.get_mut().shutdown().await.unwrap();
    }

    #[test]
    fn captive_portal_http_response_classification_rules() {
        let origin = url::Url::parse("http://relay.example.com/").unwrap();
        let empty = reqwest::header::HeaderMap::new();

        // 511 Network Authentication Required is a definite captive portal signal.
        assert_eq!(
            classify_http_response_head(
                &origin,
                reqwest::StatusCode::NETWORK_AUTHENTICATION_REQUIRED,
                &empty,
            ),
            CaptivePortalVerdict::Definite
        );

        // Cross-host redirects across 301/302/303/307/308 are definite captive portal signals.
        for code in [
            reqwest::StatusCode::MOVED_PERMANENTLY,
            reqwest::StatusCode::FOUND,
            reqwest::StatusCode::SEE_OTHER,
            reqwest::StatusCode::TEMPORARY_REDIRECT,
            reqwest::StatusCode::PERMANENT_REDIRECT,
        ] {
            for location in [
                "http://portal.hotel.local/login?next=http://relay.example.com/",
                "https://captive.airport.wifi/auth",
                "//portal.campus.edu/eportal",
                "http://192.168.1.1/login",
            ] {
                let mut headers = reqwest::header::HeaderMap::new();
                headers.insert(
                    reqwest::header::LOCATION,
                    reqwest::header::HeaderValue::from_str(location).unwrap(),
                );
                assert_eq!(
                    classify_http_response_head(&origin, code, &headers),
                    CaptivePortalVerdict::Definite,
                    "status={code} location={location}"
                );
            }

            // Same-host HTTPS upgrade or relative path redirect must NOT trigger captive portal.
            for same_host in [
                "https://relay.example.com/",
                "https://RELAY.EXAMPLE.COM:443/v1",
                "/status",
            ] {
                let mut headers = reqwest::header::HeaderMap::new();
                headers.insert(
                    reqwest::header::LOCATION,
                    reqwest::header::HeaderValue::from_str(same_host).unwrap(),
                );
                assert_eq!(
                    classify_http_response_head(&origin, code, &headers),
                    CaptivePortalVerdict::None,
                    "status={code} location={same_host}"
                );
            }
        }

        // 200 OK with Refresh header suspects captive portal when UDP is unavailable.
        let mut refresh_headers = reqwest::header::HeaderMap::new();
        refresh_headers.insert(
            reqwest::header::HeaderName::from_static("refresh"),
            reqwest::header::HeaderValue::from_static("0; url=http://portal.local/login"),
        );
        assert_eq!(
            classify_http_response_head(&origin, reqwest::StatusCode::OK, &refresh_headers),
            CaptivePortalVerdict::SuspectedOnNoUdp
        );

        // 204 No Content and 404 Not Found are normal non-portal responses.
        assert_eq!(
            classify_http_response_head(&origin, reqwest::StatusCode::NO_CONTENT, &empty),
            CaptivePortalVerdict::None
        );
        assert_eq!(
            classify_http_response_head(&origin, reqwest::StatusCode::NOT_FOUND, &empty),
            CaptivePortalVerdict::None
        );

        // HTML signatures match typical captive portal pages and avoid real iroh-relay HTML.
        assert!(has_captive_portal_html_signature(
            r#"<html><head><meta http-equiv="refresh" content="0;url=http://10.0.0.1/portal"></head></html>"#
        ));
        assert!(has_captive_portal_html_signature(
            r#"<html><script>window.location.href="http://portal.campus.edu/login";</script></html>"#
        ));
        assert!(has_captive_portal_html_signature(
            r#"<html><body><h1>Wi-Fi Login</h1><form action="/auth"><input type="password"></form></body></html>"#
        ));
        assert!(has_captive_portal_html_signature(
            "<html><body><h1>校园网认证</h1></body></html>"
        ));
        assert!(!has_captive_portal_html_signature(
            "<html><body>\n<h1>Iroh Relay</h1>\n<p>\n  This is an <a href=\"https://iroh.computer/\">Iroh</a> Relay server.\n</p>\n"
        ));
    }

    #[tokio::test]
    async fn captive_portal_redirects_and_511_mark_relay_unreachable_and_suspect_portal() {
        // 1. Cross-host 302 redirect -> Unreachable + captive_portal_suspected = Some(true).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let response = b"HTTP/1.1 302 Found\r\nLocation: http://portal.hotel.local/login\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
        let (served, report) = tokio::join!(
            tokio::time::timeout(RELAY_PROBE_TIMEOUT, serve_http_once(&listener, response)),
            run_netcheck(NetcheckConfig {
                timeout: RELAY_PROBE_TIMEOUT,
                relay_urls: vec![url],
                probe: Arc::new(NetworkProbe),
            }),
        );
        served.unwrap();
        assert_eq!(report.relays[0].probe, RelayProbeOutcome::Unreachable);
        assert_eq!(report.preferred_relay, None);
        assert_eq!(report.captive_portal_suspected, Some(true));
        assert_eq!(report.summary_code, NetcheckSummaryCode::Offline);
        assert!(report.format_human().contains("强制门户疑似:    是"));

        // 2. 511 Network Authentication Required -> Unreachable + captive_portal_suspected = Some(true).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let response = b"HTTP/1.1 511 Network Authentication Required\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
        let (served, report) = tokio::join!(
            tokio::time::timeout(RELAY_PROBE_TIMEOUT, serve_http_once(&listener, response)),
            run_netcheck(NetcheckConfig {
                timeout: RELAY_PROBE_TIMEOUT,
                relay_urls: vec![url],
                probe: Arc::new(NetworkProbe),
            }),
        );
        served.unwrap();
        assert_eq!(report.relays[0].probe, RelayProbeOutcome::Unreachable);
        assert_eq!(report.captive_portal_suspected, Some(true));

        // 3. Same-host HTTPS upgrade redirect (301) -> remains Reachable, not captive portal.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}");
        let response = format!(
            "HTTP/1.1 301 Moved Permanently\r\nLocation: https://{addr}/\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
        );
        let (served, report) = tokio::join!(
            tokio::time::timeout(
                RELAY_PROBE_TIMEOUT,
                serve_http_once(&listener, response.as_bytes()),
            ),
            run_netcheck(NetcheckConfig {
                timeout: RELAY_PROBE_TIMEOUT,
                relay_urls: vec![url],
                probe: Arc::new(NetworkProbe),
            }),
        );
        served.unwrap();
        assert!(report.relays[0].probe.rtt_ms().is_some());
        assert_eq!(report.captive_portal_suspected, None);
    }

    #[tokio::test]
    async fn captive_portal_200_html_interception_requires_udp_unavailable() {
        struct NetworkProbeWithNat(NatObservation);
        impl NetcheckProbe for NetworkProbeWithNat {
            fn observe_nat(&self) -> ProbeFuture<'_, NatObservation> {
                let nat = self.0.clone();
                Box::pin(async move { nat })
            }
            fn probe_relay<'a>(&'a self, url: &'a str) -> ProbeFuture<'a, RelayProbeOutcome> {
                static PROBE: NetworkProbe = NetworkProbe;
                PROBE.probe_relay(url)
            }
        }

        let portal_body = r#"<html><head><meta http-equiv="refresh" content="0;url=http://portal.wifi/login"></head><body>Please sign in</body></html>"#;
        let portal_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{portal_body}",
            portal_body.len()
        );

        // With udp_available == false, 200 OK captive-portal HTML marks relay Unreachable + suspected.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (served, report) = tokio::join!(
            tokio::time::timeout(
                RELAY_PROBE_TIMEOUT,
                serve_http_once(&listener, portal_resp.as_bytes()),
            ),
            run_netcheck(NetcheckConfig {
                timeout: RELAY_PROBE_TIMEOUT,
                relay_urls: vec![url],
                probe: Arc::new(NetworkProbeWithNat(NatObservation::default())),
            }),
        );
        served.unwrap();
        assert!(!report.udp_available);
        assert_eq!(report.relays[0].probe, RelayProbeOutcome::Unreachable);
        assert_eq!(report.preferred_relay, None);
        assert_eq!(report.captive_portal_suspected, Some(true));
        assert_eq!(report.summary_code, NetcheckSummaryCode::Offline);

        // With udp_available == true, 200 OK HTML heuristic does not downgrade the relay.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let nat_ok = NatObservation {
            ipv4: Some(ObservedEndpoint {
                address: "203.0.113.1:1234".parse().unwrap(),
                mapping_varies_by_dest_ip: None,
            }),
            ..Default::default()
        };
        let (served, report) = tokio::join!(
            tokio::time::timeout(
                RELAY_PROBE_TIMEOUT,
                serve_http_once(&listener, portal_resp.as_bytes()),
            ),
            run_netcheck(NetcheckConfig {
                timeout: RELAY_PROBE_TIMEOUT,
                relay_urls: vec![url],
                probe: Arc::new(NetworkProbeWithNat(nat_ok)),
            }),
        );
        served.unwrap();
        assert!(report.udp_available);
        assert!(report.relays[0].probe.rtt_ms().is_some());
        assert_eq!(report.captive_portal_suspected, None);

        // A real iroh-relay 200 OK HTML root page must remain Reachable even when udp_available == false.
        let relay_body = "<html><body>\n<h1>Iroh Relay</h1>\n<p>\n  This is an <a href=\"https://iroh.computer/\">Iroh</a> Relay server.\n</p>\n";
        let relay_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{relay_body}",
            relay_body.len()
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (served, report) = tokio::join!(
            tokio::time::timeout(
                RELAY_PROBE_TIMEOUT,
                serve_http_once(&listener, relay_resp.as_bytes()),
            ),
            run_netcheck(NetcheckConfig {
                timeout: RELAY_PROBE_TIMEOUT,
                relay_urls: vec![url],
                probe: Arc::new(NetworkProbeWithNat(NatObservation::default())),
            }),
        );
        served.unwrap();
        assert!(!report.udp_available);
        assert!(report.relays[0].probe.rtt_ms().is_some());
        assert_eq!(report.captive_portal_suspected, None);
        assert_eq!(report.summary_code, NetcheckSummaryCode::RelayOnly);
    }

    #[test]
    fn local_ip_availability_includes_default_or_gateway_virtual_bridge_and_excludes_local_only_virtuals()
    {
        use std::net::{Ipv4Addr, Ipv6Addr};

        use netwatch::interfaces::{
            Interface, InterfaceKind, InterfaceSpec, IpNet, Ipv4Net, Ipv6AddrFlags, Ipv6Net, State,
        };

        let make_bridge = |name: &str, friendly: &str, index: u32, is_default_route: bool| {
            Interface::from_spec(InterfaceSpec {
                name: name.to_string(),
                friendly_name: Some(friendly.to_string()),
                description: Some("Hyper-V Virtual Ethernet Adapter".to_string()),
                index,
                is_up: true,
                mac_addr: None,
                addrs: vec![
                    IpNet::V4(Ipv4Net::new(Ipv4Addr::new(192, 168, 5, 165), 24).unwrap()),
                    IpNet::V6 {
                        net: Ipv6Net::new(
                            "2408:8409:1823:b0c::5".parse::<Ipv6Addr>().unwrap(),
                            64,
                        )
                        .unwrap(),
                        scope_id: 0,
                        flags: Ipv6AddrFlags::default(),
                    },
                ],
                kind: InterfaceKind::VirtualBridge,
                is_default_route,
            })
        };

        // MAIN Hyper-V external switch as default route -> (true, true).
        let default_bridge = make_bridge("{GUID-BRIDGE}", "vEthernet (bridge)", 12, true);
        let default_state =
            State::from_interfaces(vec![default_bridge], Some("{GUID-BRIDGE}".to_string()));
        assert_eq!(local_ip_availability(&default_state), (true, true));

        // Full-tunnel VPN takes default route, while `vEthernet (bridge)` still has a real LAN
        // gateway -> netcheck still reports (true, true).
        let gateway_bridge =
            make_bridge("{GUID-BRIDGE}", "vEthernet (bridge)", 12, false).with_lan_gateway(true);
        let vpn_tunnel = Interface::from_spec(InterfaceSpec {
            name: "{GUID-VPN}".to_string(),
            friendly_name: Some("WireGuard".to_string()),
            description: Some("WireGuard Tunnel".to_string()),
            index: 25,
            is_up: true,
            mac_addr: None,
            addrs: vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(10, 8, 0, 2), 24).unwrap(),
            )],
            kind: InterfaceKind::Tunnel,
            is_default_route: true,
        });
        let vpn_state = State::from_interfaces(
            vec![gateway_bridge, vpn_tunnel],
            Some("{GUID-VPN}".to_string()),
        );
        assert_eq!(local_ip_availability(&vpn_state), (true, true));

        // Local-only WSL bridge + MioCube Wintun (`fd39::`) must remain (false, false).
        let wsl_bridge = Interface::from_spec(InterfaceSpec {
            name: "{GUID-WSL}".to_string(),
            friendly_name: Some("vEthernet (WSL)".to_string()),
            description: Some("Hyper-V Virtual Ethernet Adapter".to_string()),
            index: 15,
            is_up: true,
            mac_addr: None,
            addrs: vec![IpNet::V4(
                Ipv4Net::new(Ipv4Addr::new(172, 24, 16, 1), 20).unwrap(),
            )],
            kind: InterfaceKind::VirtualBridge,
            is_default_route: false,
        });
        let miocube_tun = Interface::from_spec(InterfaceSpec {
            name: "{GUID-MIOCUBE}".to_string(),
            friendly_name: Some("MioCube".to_string()),
            description: Some("MioCube Wintun Tunnel".to_string()),
            index: 77,
            is_up: true,
            mac_addr: None,
            addrs: vec![IpNet::V6 {
                net: Ipv6Net::new("fd39:1234::1".parse::<Ipv6Addr>().unwrap(), 64).unwrap(),
                scope_id: 0,
                flags: Ipv6AddrFlags::default(),
            }],
            kind: InterfaceKind::Tunnel,
            is_default_route: false,
        });
        let virtual_only = State::from_interfaces(vec![wsl_bridge, miocube_tun], None);
        assert_eq!(local_ip_availability(&virtual_only), (false, false));
    }

    #[test]
    fn https_observations_populate_and_merge_ipv6_even_when_ipv4_already_present_with_redaction() {
        use crate::https_observation::{
            ObservedExternalAddr, ObservedTransport, RecordedObservationSample,
        };

        let existing_v4: SocketAddr = "203.0.113.10:50000".parse().unwrap();
        let observed_v6_a: SocketAddr = "[2408:8409:1823:b0c::5]:54321".parse().unwrap();
        let observed_v6_b: SocketAddr = "[2408:8409:1823:b0c::5]:54321".parse().unwrap();
        let mut observation = NatObservation {
            ipv4: Some(ObservedEndpoint {
                address: existing_v4,
                mapping_varies_by_dest_ip: None,
            }),
            ipv6: None,
            ..Default::default()
        };

        let records = vec![
            RecordedObservationSample {
                kind: miocube_types::network_policy::ObservationTransportKind::HttpsObserve,
                url: "https://observe.jasper1024.com".into(),
                sample: ObservedExternalAddr {
                    remote_observer: "104.21.40.101:443".parse().unwrap(),
                    observed_addr: "198.51.100.77:51000".parse().unwrap(),
                    protocol: ObservedTransport::UdpHttp3,
                },
            },
            RecordedObservationSample {
                kind: miocube_types::network_policy::ObservationTransportKind::HttpsObserve,
                url: "https://observe.jasper1024.com".into(),
                sample: ObservedExternalAddr {
                    remote_observer: "[2606:4700:3030::1]:443".parse().unwrap(),
                    observed_addr: observed_v6_a,
                    protocol: ObservedTransport::UdpHttp3,
                },
            },
            RecordedObservationSample {
                kind: miocube_types::network_policy::ObservationTransportKind::Stun,
                url: "stun://stun.cloudflare.com:3478/".into(),
                sample: ObservedExternalAddr {
                    remote_observer: "[2606:4700:4700::1111]:3478".parse().unwrap(),
                    observed_addr: observed_v6_b,
                    protocol: ObservedTransport::Stun,
                },
            },
            RecordedObservationSample {
                kind: miocube_types::network_policy::ObservationTransportKind::HttpsObserve,
                url: "https://observe.jasper1024.com".into(),
                sample: ObservedExternalAddr {
                    remote_observer: "172.67.184.88:443".parse().unwrap(),
                    observed_addr: "192.0.2.55:9999".parse().unwrap(),
                    protocol: ObservedTransport::TcpHttp1,
                },
            },
        ];

        merge_observation_records(&mut observation, &records);
        assert_eq!(
            observation.ipv4.as_ref().map(|e| e.address),
            Some(existing_v4),
            "existing IPv4 observation must remain intact"
        );
        assert_eq!(
            observation.ipv6.as_ref().map(|e| e.address),
            Some(observed_v6_a),
            "IPv6 observation must be merged even when IPv4 was already present"
        );
        assert_eq!(observation.mapping_varies_by_dest_ip, Some(false));

        let unredacted = records_to_https_observation_dtos(&records, false);
        assert_eq!(
            unredacted.len(),
            3,
            "https_observations must include only HttpsObserve rules and exclude Stun/IrohQad"
        );
        assert_eq!(unredacted[0].url, "https://observe.jasper1024.com");
        assert_eq!(unredacted[0].protocol, "udp_http3");
        assert_eq!(
            unredacted[0].address,
            "198.51.100.77:51000".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(unredacted[1].protocol, "udp_http3");
        assert_eq!(unredacted[1].address, observed_v6_a);
        assert_eq!(unredacted[2].protocol, "tcp_http1");

        let redacted = records_to_https_observation_dtos(&records, true);
        assert_eq!(
            redacted[0].address,
            "198.51.0.0:0".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            redacted[1].address,
            "[2408:8409:1823::]:0".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            redacted[2].address,
            "192.0.0.0:0".parse::<SocketAddr>().unwrap()
        );
    }

    #[tokio::test]
    async fn warm_keep_alive_relay_probe_calibrates_down_cold_handshake_inflation() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen_srv = Arc::clone(&seen_requests);
        let serve = async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            // Request 1: cold GET with simulated 200ms handshake/setup delay, keep-alive.
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("GET / "));
            loop {
                line.clear();
                stream.read_line(&mut line).await.unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            seen_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(200)).await;
            stream
                .get_mut()
                .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();

            // Request 2: warm HEAD on the SAME keep-alive connection with ~0ms RTT.
            line.clear();
            stream.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("HEAD / "));
            loop {
                line.clear();
                stream.read_line(&mut line).await.unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            seen_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            stream
                .get_mut()
                .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            let _ = stream.get_mut().shutdown().await;
        };
        let (served, outcome) = tokio::join!(
            tokio::time::timeout(RELAY_PROBE_TIMEOUT, serve),
            probe_relay_with(
                &url,
                RelayProtocols::HttpOnly,
                RELAY_PROBE_TIMEOUT,
                connect_tcp_origin,
                || http_client(rustls::RootCertStore::empty()),
            ),
        );
        served.unwrap();
        assert_eq!(seen_requests.load(std::sync::atomic::Ordering::SeqCst), 2);
        let rtt = outcome.rtt_ms().expect("relay should be Reachable");
        assert!(
            rtt < 120,
            "warm keep-alive calibration should report 1-RTT instead of 200ms cold delay, got {rtt}ms"
        );
    }
}

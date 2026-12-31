//! Zero-new-crate HTTPS observation client (HTTP/3 over UDP via `noq_proto` + `rustls`,
//! HTTP/1.1 over TCP via `tokio_rustls`) and encrypted-first early-stop observation runner.
//!
//! Designed to work with Anycast observation endpoints such as `https://observe.jasper1024.com`,
//! where a single hostname resolves to two distinct remote Anycast IPs and returns the caller's
//! observed external address via `X-Observed-IP`, `X-Observed-Port`, and optional
//! `X-Observed-Protocol` response headers.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    num::NonZeroUsize,
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use miocube_types::network_policy::{ObservationRule, ObservationTransportKind};
use noq_proto::{
    ClientConfig as QuicProtoClientConfig, DatagramEvent, Dir, Endpoint as QuicProtoEndpoint,
    EndpointConfig as QuicProtoEndpointConfig, Event as QuicProtoEvent, FourTuple, ReadError,
    StreamEvent, StreamId, TransportConfig as QuicProtoTransportConfig, VarInt, WriteError,
    crypto::rustls::QuicClientConfig as NoqRustlsClientConfig,
};
use rustls::{RootCertStore, pki_types::ServerName};
use thiserror::Error;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpSocket, UdpSocket, lookup_host},
    time,
};
use tokio_rustls::TlsConnector;
use url::{Host, Url};

/// Default number of distinct remote IP observation samples required for NAT classification.
pub const OBSERVATION_SAMPLE_TARGET: usize = 2;

/// Maximum distinct resolved Anycast IPs probed per observer rule and address family.
pub const MAX_ANYCAST_IPS_PER_RULE: usize = 2;

/// Default timeout per individual observation probe.
pub const DEFAULT_OBSERVATION_TIMEOUT: Duration = Duration::from_secs(5);

const MAX_H3_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_HTTP1_HEADER_BYTES: usize = 16 * 1024;
const STUN_MAGIC_COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];

const H3_STREAM_TYPE_CONTROL: u64 = 0x00;
const H3_STREAM_TYPE_QPACK_ENCODER: u64 = 0x02;
const H3_STREAM_TYPE_QPACK_DECODER: u64 = 0x03;
const H3_FRAME_HEADERS: u64 = 0x01;
const H3_FRAME_SETTINGS: u64 = 0x04;
const H3_NO_ERROR: u32 = 0x0100;

/// Target IP address family for observation probes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObservationAddressFamily {
    Ipv4,
    Ipv6,
}

impl ObservationAddressFamily {
    /// Returns whether `ip` belongs to this address family (after canonicalizing IPv4-mapped IPv6).
    pub fn matches_ip(self, ip: IpAddr) -> bool {
        match (self, ip.to_canonical()) {
            (Self::Ipv4, IpAddr::V4(_)) | (Self::Ipv6, IpAddr::V6(_)) => true,
            _ => false,
        }
    }
}

/// Transport mechanism that produced an external address observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObservedTransport {
    UdpHttp3,
    TcpHttp1,
    IrohQad,
    Stun,
}

impl ObservedTransport {
    /// Canonical lowercase wire label used in IPC / CLI diagnostic DTOs.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UdpHttp3 => "udp_http3",
            Self::TcpHttp1 => "tcp_http1",
            Self::IrohQad => "iroh_qad",
            Self::Stun => "stun",
        }
    }

    /// Returns whether this transport observes the endpoint's UDP hole-punching mapping.
    pub fn is_udp(self) -> bool {
        matches!(self, Self::UdpHttp3 | Self::IrohQad | Self::Stun)
    }
}

/// Single observed external socket address reported by a remote observer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedExternalAddr {
    /// Resolved remote observer socket address that answered the probe.
    pub remote_observer: SocketAddr,
    /// Caller's external socket address as seen by the remote observer.
    pub observed_addr: SocketAddr,
    /// Transport protocol used / reported for this observation.
    pub protocol: ObservedTransport,
}

/// One accepted observation sample paired with the observer rule kind and URL that produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedObservationSample {
    pub kind: ObservationTransportKind,
    pub url: String,
    pub sample: ObservedExternalAddr,
}

/// Output of [`run_ordered_observation`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderedObservationResult {
    /// Accepted samples deduplicated by distinct canonical remote `IpAddr`, in probe order.
    pub samples: Vec<ObservedExternalAddr>,
    /// Accepted samples paired with their observer URL, in the same order as `samples`.
    pub records: Vec<RecordedObservationSample>,
    /// Number of enabled rules attempted before early-stop or exhaustion.
    pub rules_attempted: usize,
    /// True when the runner stopped early upon collecting `sample_target` distinct remote IPs.
    pub stopped_early: bool,
}

/// Errors produced by HTTPS/QPACK/HTTP/3/STUN observation routines.
#[derive(Debug, Error)]
pub enum HttpsObservationError {
    #[error("invalid observer URL `{url}`: {reason}")]
    InvalidUrl { url: String, reason: String },
    #[error("DNS resolution failed for `{host}`: {source}")]
    DnsResolution {
        host: String,
        #[source]
        source: io::Error,
    },
    #[error("no usable IP address resolved for `{host}`")]
    NoAddressForFamily { host: String },
    #[error("TLS configuration failed: {0}")]
    TlsConfig(String),
    #[error("invalid TLS server name `{0}`")]
    InvalidServerName(String),
    #[error("QUIC connect failed: {0}")]
    QuicConnect(String),
    #[error("QUIC connection lost: {0}")]
    QuicConnectionLost(String),
    #[error("HTTP/3 protocol error: {0}")]
    Http3Protocol(String),
    #[error("QPACK decode error: {0}")]
    QpackDecode(String),
    #[error("HTTP/1.1 protocol error: {0}")]
    Http1Protocol(String),
    #[error("unexpected HTTP status {0}")]
    UnexpectedHttpStatus(u16),
    #[error("observer response missing valid X-Observed-IP / X-Observed-Port headers")]
    MissingObservedHeaders,
    #[error("STUN protocol error: {0}")]
    StunProtocol(String),
    #[error("observation probe timed out")]
    Timeout,
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Boxed async future used by pluggable resolver and probe hooks.
pub type BoxObservationFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, HttpsObservationError>> + Send + 'a>>;

/// Custom DNS resolver hook returning up to N candidate socket addresses for `(host, port, family)`.
pub type ResolveFn = Arc<
    dyn Fn(String, u16, ObservationAddressFamily) -> BoxObservationFuture<'static, Vec<SocketAddr>>
        + Send
        + Sync,
>;

/// Custom probe hook for `IrohQad` or `Stun` rules receiving `(rule_url, resolved_remote_addr)`.
pub type ProbeTargetFn = Arc<
    dyn Fn(String, SocketAddr) -> BoxObservationFuture<'static, ObservedExternalAddr> + Send + Sync,
>;

/// Custom HTTP/3 probe hook that executes an HTTP/3 request over a live endpoint's
/// primary UDP socket and returns the raw HTTP/3 response stream bytes.
pub type MainSocketH3ProbeFn = Arc<
    dyn Fn(
            SocketAddr,
            String,
            Vec<u8>,
            Arc<rustls::ClientConfig>,
            Duration,
        ) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send>>
        + Send
        + Sync,
>;

/// Configuration for [`run_ordered_observation`].
#[derive(Clone)]
pub struct OrderedObservationConfig {
    /// Target IP address family.
    pub family: ObservationAddressFamily,
    /// When `true`, `ObservationTransportKind::HttpsObserve` probes use HTTP/3 over UDP;
    /// when `false`, they use HTTP/1.1 over TCP.
    pub use_udp_http3: bool,
    /// Optional local bind address (e.g. fixed UDP/TCP listen port).
    pub local_bind: Option<SocketAddr>,
    /// Optional custom rustls `ClientConfig` (defaults to WebPKI roots when `None`).
    pub tls_config: Option<Arc<rustls::ClientConfig>>,
    /// Per-probe timeout.
    pub probe_timeout: Duration,
    /// Distinct remote `IpAddr` sample target before stopping early (default `2`).
    pub sample_target: usize,
    /// Maximum distinct resolved IPs probed per rule (default `2`).
    pub max_ips_per_rule: usize,
    /// Optional custom resolver (defaults to system DNS via `tokio::net::lookup_host`).
    pub resolver: Option<ResolveFn>,
    /// Optional primary UDP socket HTTP/3 probe closure (e.g. wired to
    /// `RestrictedEndpoint::exchange_main_socket_h3`). When `Some` and
    /// `use_udp_http3 == true`, HTTPS probes execute serially on the primary UDP
    /// socket instead of creating an ephemeral `shared_udp`.
    pub main_socket_h3: Option<MainSocketH3ProbeFn>,
    /// Optional custom QAD probe closure (when `None`, `IrohQad` rules are skipped).
    pub qad_probe: Option<ProbeTargetFn>,
    /// Optional custom STUN probe closure (when `None`, direct RFC 8489 UDP STUN is used).
    pub stun_probe: Option<ProbeTargetFn>,
}

impl Default for OrderedObservationConfig {
    fn default() -> Self {
        Self {
            family: ObservationAddressFamily::Ipv4,
            use_udp_http3: true,
            local_bind: None,
            tls_config: None,
            probe_timeout: DEFAULT_OBSERVATION_TIMEOUT,
            sample_target: OBSERVATION_SAMPLE_TARGET,
            max_ips_per_rule: MAX_ANYCAST_IPS_PER_RULE,
            resolver: None,
            main_socket_h3: None,
            qad_probe: None,
            stun_probe: None,
        }
    }
}

/// Builds a default rustls `ClientConfig` using the workspace `ring` provider and `webpki-roots`.
pub fn default_tls_client_config(
    alpn_protocols: Vec<Vec<u8>>,
) -> Result<Arc<rustls::ClientConfig>, HttpsObservationError> {
    let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|err| HttpsObservationError::TlsConfig(err.to_string()))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    config.alpn_protocols = alpn_protocols;
    Ok(Arc::new(config))
}

fn prepare_tls_config(
    custom: Option<Arc<rustls::ClientConfig>>,
    alpn: &[u8],
) -> Result<Arc<rustls::ClientConfig>, HttpsObservationError> {
    match custom {
        Some(cfg) => {
            let mut cloned = (*cfg).clone();
            cloned.alpn_protocols = vec![alpn.to_vec()];
            Ok(Arc::new(cloned))
        }
        None => default_tls_client_config(vec![alpn.to_vec()]),
    }
}

/// Resolves up to `limit` distinct canonical remote `IpAddr`s matching `family` for `host:port`.
pub async fn resolve_anycast_addrs(
    host: &str,
    port: u16,
    family: ObservationAddressFamily,
    limit: usize,
) -> Result<Vec<SocketAddr>, HttpsObservationError> {
    let limit = limit.max(1);
    if let Ok(ip) = host.parse::<IpAddr>() {
        let canonical = ip.to_canonical();
        if family.matches_ip(canonical) && is_valid_remote_ip(canonical) {
            return Ok(vec![SocketAddr::new(canonical, port)]);
        }
        return Err(HttpsObservationError::NoAddressForFamily {
            host: host.to_owned(),
        });
    }
    let iter = lookup_host((host, port))
        .await
        .map_err(|source| HttpsObservationError::DnsResolution {
            host: host.to_owned(),
            source,
        })?;
    let mut distinct = Vec::with_capacity(limit);
    let mut seen_ips = HashSet::with_capacity(limit);
    for addr in iter {
        let ip = addr.ip().to_canonical();
        if !family.matches_ip(ip) || !is_valid_remote_ip(ip) {
            continue;
        }
        if seen_ips.insert(ip) {
            distinct.push(SocketAddr::new(ip, port));
            if distinct.len() >= limit {
                break;
            }
        }
    }
    if distinct.is_empty() {
        return Err(HttpsObservationError::NoAddressForFamily {
            host: host.to_owned(),
        });
    }
    Ok(distinct)
}

fn is_valid_remote_ip(ip: IpAddr) -> bool {
    !ip.is_unspecified()
        && !ip.is_multicast()
        && !matches!(ip, IpAddr::V4(v4) if v4.is_broadcast())
}

fn is_valid_observed_addr(addr: SocketAddr) -> bool {
    addr.port() != 0 && is_valid_remote_ip(addr.ip().to_canonical())
}

fn format_authority(host: &str, port: u16) -> String {
    let needs_brackets = host.contains(':') && !host.starts_with('[');
    if port == 443 {
        if needs_brackets {
            format!("[{host}]")
        } else {
            host.to_owned()
        }
    } else if needs_brackets {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn normalize_path(path: &str) -> Result<String, HttpsObservationError> {
    let trimmed = path.trim();
    if trimmed
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b < 0x20 || b == 0x7f || b.is_ascii_whitespace())
    {
        return Err(HttpsObservationError::InvalidUrl {
            url: path.to_owned(),
            reason: "path contains forbidden control or whitespace bytes".to_owned(),
        });
    }
    if trimmed.is_empty() || trimmed == "/" {
        Ok(miocube_types::network_policy::OFFICIAL_HTTPS_OBSERVER_DEFAULT_PATH.to_owned())
    } else if trimmed.starts_with('/') {
        Ok(trimmed.to_owned())
    } else {
        Ok(format!("/{trimmed}"))
    }
}

#[derive(Debug, Clone)]
struct ParsedObserverTarget {
    host: String,
    port: u16,
    path: String,
}

fn parse_observer_url(
    raw_url: &str,
    default_port: u16,
) -> Result<ParsedObserverTarget, HttpsObservationError> {
    let parsed = Url::parse(raw_url).map_err(|err| HttpsObservationError::InvalidUrl {
        url: raw_url.to_owned(),
        reason: err.to_string(),
    })?;
    let host = match parsed.host() {
        Some(Host::Domain(domain)) if !domain.is_empty() => domain.to_owned(),
        Some(Host::Ipv4(ip)) => ip.to_string(),
        Some(Host::Ipv6(ip)) => ip.to_string(),
        _ => {
            return Err(HttpsObservationError::InvalidUrl {
                url: raw_url.to_owned(),
                reason: "missing host".to_owned(),
            });
        }
    };
    let port = parsed.port().unwrap_or(default_port);
    if port == 0 {
        return Err(HttpsObservationError::InvalidUrl {
            url: raw_url.to_owned(),
            reason: "port must be non-zero".to_owned(),
        });
    }
    let path = normalize_path(parsed.path())?;
    Ok(ParsedObserverTarget { host, port, path })
}

fn parse_observed_transport(
    header_value: Option<&str>,
    fallback: ObservedTransport,
) -> ObservedTransport {
    let Some(raw) = header_value else {
        return fallback;
    };
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "h3" | "http/3" | "http/3.0" | "quic" | "udp" => ObservedTransport::UdpHttp3,
        "http/1.1" | "http/1.0" | "h2" | "http/2" | "http/2.0" | "tcp" => {
            ObservedTransport::TcpHttp1
        }
        "qad" | "iroh-qad" => ObservedTransport::IrohQad,
        "stun" => ObservedTransport::Stun,
        _ => fallback,
    }
}

fn extract_observed_addr(
    headers: &[(String, String)],
    remote_observer: SocketAddr,
    default_transport: ObservedTransport,
) -> Result<ObservedExternalAddr, HttpsObservationError> {
    let mut ip_val: Option<&str> = None;
    let mut port_val: Option<&str> = None;
    let mut proto_val: Option<&str> = None;

    for (name, value) in headers {
        if name.eq_ignore_ascii_case("x-observed-ip") {
            ip_val = Some(value.trim());
        } else if name.eq_ignore_ascii_case("x-observed-port") {
            port_val = Some(value.trim());
        } else if name.eq_ignore_ascii_case("x-observed-protocol") {
            proto_val = Some(value.trim());
        }
    }

    let ip: IpAddr = ip_val
        .and_then(|s| s.parse::<IpAddr>().ok())
        .map(|ip| ip.to_canonical())
        .ok_or(HttpsObservationError::MissingObservedHeaders)?;
    let port: u16 = port_val
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or(HttpsObservationError::MissingObservedHeaders)?;
    let observed_addr = SocketAddr::new(ip, port);
    if !is_valid_observed_addr(observed_addr) {
        return Err(HttpsObservationError::MissingObservedHeaders);
    }
    let protocol = parse_observed_transport(proto_val, default_transport);
    Ok(ObservedExternalAddr {
        remote_observer,
        observed_addr,
        protocol,
    })
}

/// Classifies NAT mapping behavior from ordered observation samples, deduplicating by
/// distinct canonical remote `IpAddr` before delegating to [`crate::nat_selector::classify`].
pub fn classify_observed_nat(
    samples: &[ObservedExternalAddr],
    local_ips: &[IpAddr],
) -> Option<crate::nat_selector::NatFeature> {
    let mut seen_remote_ips = HashSet::with_capacity(samples.len());
    let mut mapped = Vec::with_capacity(samples.len());
    for sample in samples {
        let remote_ip = sample.remote_observer.ip().to_canonical();
        if seen_remote_ips.insert(remote_ip) {
            mapped.push(sample.observed_addr);
        }
    }
    crate::nat_selector::classify(&mapped, local_ips)
}

// ---------------------------------------------------------------------------
// HTTP/3 over UDP observer (using workspace `noq_proto` + `rustls`)
// ---------------------------------------------------------------------------

fn map_main_socket_h3_io_err(err: io::Error) -> HttpsObservationError {
    if err.kind() == io::ErrorKind::TimedOut {
        HttpsObservationError::Timeout
    } else {
        HttpsObservationError::Io(err)
    }
}

/// Builds a [`MainSocketH3ProbeFn`] bound to `endpoint`'s primary UDP socket via
/// [`iroh::endpoint::RestrictedEndpoint::exchange_main_socket_h3`].
pub fn main_socket_h3_probe_for_endpoint(
    endpoint: iroh::endpoint::RestrictedEndpoint,
) -> MainSocketH3ProbeFn {
    Arc::new(move |remote, server_name, request_frame, tls_config, timeout| {
        let endpoint = endpoint.clone();
        Box::pin(async move {
            let resp = endpoint
                .exchange_main_socket_h3(
                    remote,
                    &server_name,
                    &request_frame,
                    tls_config,
                    timeout,
                )
                .await?;
            Ok(resp.raw_h3_stream)
        })
    })
}

#[derive(Debug)]
struct DefaultMemberHttpsUdpCodec {
    tls: Arc<rustls::ClientConfig>,
}

impl iroh::endpoint::MemberHttpsUdpCodec for DefaultMemberHttpsUdpCodec {
    fn tls_config(&self) -> Arc<rustls::ClientConfig> {
        self.tls.clone()
    }

    fn encode_request(
        &self,
        observer: &iroh::RelayUrl,
        destination: SocketAddr,
    ) -> io::Result<(String, Vec<u8>)> {
        let parsed = parse_observer_url(observer.as_str(), 443)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
        let authority = format_authority(&parsed.host, destination.port());
        let frame = encode_h3_get_request_frame(&authority, &parsed.path);
        Ok((parsed.host, frame))
    }

    fn decode_response(
        &self,
        raw_h3_stream: &[u8],
        destination: SocketAddr,
    ) -> io::Result<SocketAddr> {
        match try_extract_h3_response(raw_h3_stream, destination) {
            Ok(Some(obs)) => Ok(obs.observed_addr),
            Ok(None) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP/3 observer response missing observed address headers",
            )),
            Err(err) => Err(io::Error::new(io::ErrorKind::InvalidData, err.to_string())),
        }
    }
}

/// Returns a shared [`iroh::endpoint::MemberHttpsUdpCodec`] backed by MioCube's
/// WebPKI roots and RFC 9114 QPACK HTTP/3 observer parser.
pub fn default_member_https_udp_codec() -> Option<Arc<dyn iroh::endpoint::MemberHttpsUdpCodec>> {
    let tls = prepare_tls_config(None, b"h3").ok()?;
    Some(Arc::new(DefaultMemberHttpsUdpCodec { tls }))
}

fn to_iroh_observation_family(
    family: ObservationAddressFamily,
) -> iroh::endpoint::ObservationFamily {
    match family {
        ObservationAddressFamily::Ipv4 => iroh::endpoint::ObservationFamily::Ipv4,
        ObservationAddressFamily::Ipv6 => iroh::endpoint::ObservationFamily::Ipv6,
    }
}

fn parse_qad_relay_url(raw: &str) -> Result<iroh::RelayUrl, HttpsObservationError> {
    let trimmed = raw.trim();
    let candidate = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    };
    candidate
        .parse::<iroh::RelayUrl>()
        .map_err(|err| HttpsObservationError::InvalidUrl {
            url: raw.to_owned(),
            reason: err.to_string(),
        })
}

fn parse_udp_stun_observer_url(raw: &str) -> Result<iroh::RelayUrl, HttpsObservationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(HttpsObservationError::InvalidUrl {
            url: raw.to_owned(),
            reason: "empty STUN observer URL".to_owned(),
        });
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("stun+tcp://") || lower.starts_with("stuns://") {
        return Err(HttpsObservationError::InvalidUrl {
            url: raw.to_owned(),
            reason: "non-UDP STUN scheme is not valid for main-socket UDP observation".to_owned(),
        });
    }
    let normalized = if lower.starts_with("stun://") {
        trimmed.to_owned()
    } else if let Some(rest) = trimmed
        .strip_prefix("stun:")
        .or_else(|| trimmed.strip_prefix("STUN:"))
    {
        format!("stun://{}", rest.trim_start_matches('/'))
    } else {
        format!("stun://{trimmed}")
    };
    let parsed = parse_observer_url(&normalized, 3478)?;
    let host_part = if parsed.host.contains(':') && !parsed.host.starts_with('[') {
        format!("[{}]", parsed.host)
    } else {
        parsed.host
    };
    let canonical = format!("stun://{host_part}:{}/", parsed.port);
    canonical
        .parse::<iroh::RelayUrl>()
        .map_err(|err| HttpsObservationError::InvalidUrl {
            url: raw.to_owned(),
            reason: err.to_string(),
        })
}

/// Builds a [`ProbeTargetFn`] that probes QUIC Address Discovery (QAD) directly
/// over `endpoint`'s real hole-punching QUIC UDP socket for `family`.
pub fn main_socket_qad_probe_for_endpoint(
    endpoint: iroh::endpoint::RestrictedEndpoint,
    family: ObservationAddressFamily,
    probe_timeout: Duration,
) -> ProbeTargetFn {
    let iroh_family = to_iroh_observation_family(family);
    Arc::new(move |target_url, remote| {
        let endpoint = endpoint.clone();
        Box::pin(async move {
            let relay_url = parse_qad_relay_url(&target_url)?;
            let mut relay = iroh::RelayConfig::from(relay_url);
            if let Some(quic) = &mut relay.quic {
                quic.port = remote.port();
                match remote.ip().to_canonical() {
                    IpAddr::V4(v4) => {
                        quic.dial_addresses.ipv4 = Some(v4);
                        quic.dial_addresses.ipv6 = None;
                    }
                    IpAddr::V6(v6) => {
                        quic.dial_addresses.ipv4 = None;
                        quic.dial_addresses.ipv6 = Some(v6);
                    }
                }
            }
            let qad_map = iroh::RelayMap::from_iter([relay]);
            let deadline = tokio::time::Instant::now() + probe_timeout;
            let seq = endpoint
                .observe_udp_mapping_round_for_family_until(&qad_map, &[], iroh_family, deadline)
                .await
                .map_err(map_main_socket_h3_io_err)?;
            let sample = seq
                .samples
                .into_iter()
                .find(|s| family.matches_ip(s.mapped.ip()) && is_valid_observed_addr(s.mapped))
                .ok_or(HttpsObservationError::MissingObservedHeaders)?;
            Ok(ObservedExternalAddr {
                remote_observer: sample.destination,
                observed_addr: sample.mapped,
                protocol: ObservedTransport::IrohQad,
            })
        })
    })
}

/// Builds a [`ProbeTargetFn`] that probes UDP STUN directly over `endpoint`'s
/// real hole-punching QUIC UDP socket for `family` (never binding an ephemeral
/// socket). A per-run sample cache keyed by normalized STUN URL avoids double
/// wire probes when `run_ordered_observation` iterates up to 2 Anycast IPs of
/// the same STUN rule.
pub fn main_socket_stun_probe_for_endpoint(
    endpoint: iroh::endpoint::RestrictedEndpoint,
    family: ObservationAddressFamily,
    probe_timeout: Duration,
) -> ProbeTargetFn {
    let iroh_family = to_iroh_observation_family(family);
    let cached_rounds: Arc<Mutex<HashMap<String, Vec<(SocketAddr, SocketAddr)>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    Arc::new(move |target_url, remote| {
        let endpoint = endpoint.clone();
        let cached_rounds = Arc::clone(&cached_rounds);
        Box::pin(async move {
            let stun_url = parse_udp_stun_observer_url(&target_url)?;
            let cache_key = stun_url.to_string();
            let remote_ip = remote.ip().to_canonical();

            let take_cached = || -> Option<Option<(SocketAddr, SocketAddr)>> {
                let mut guard = cached_rounds.lock().unwrap_or_else(|e| e.into_inner());
                let entries = guard.get_mut(&cache_key)?;
                if let Some(idx) = entries
                    .iter()
                    .position(|(dest, _)| dest.ip().to_canonical() == remote_ip)
                {
                    return Some(Some(entries.remove(idx)));
                }
                if !entries.is_empty() {
                    return Some(Some(entries.remove(0)));
                }
                Some(None)
            };

            if let Some(cached) = take_cached() {
                let (destination, mapped) =
                    cached.ok_or(HttpsObservationError::MissingObservedHeaders)?;
                return Ok(ObservedExternalAddr {
                    remote_observer: destination,
                    observed_addr: mapped,
                    protocol: ObservedTransport::Stun,
                });
            }

            let deadline = tokio::time::Instant::now() + probe_timeout;
            let seq = endpoint
                .observe_udp_mapping_round_for_family_until(
                    &iroh::RelayMap::empty(),
                    &[stun_url],
                    iroh_family,
                    deadline,
                )
                .await
                .map_err(map_main_socket_h3_io_err)?;
            let mut valid: Vec<(SocketAddr, SocketAddr)> = seq
                .samples
                .into_iter()
                .filter(|s| family.matches_ip(s.mapped.ip()) && is_valid_observed_addr(s.mapped))
                .map(|s| (s.destination, s.mapped))
                .collect();
            let chosen = if let Some(idx) = valid
                .iter()
                .position(|(dest, _)| dest.ip().to_canonical() == remote_ip)
            {
                Some(valid.remove(idx))
            } else if !valid.is_empty() {
                Some(valid.remove(0))
            } else {
                None
            };
            cached_rounds
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(cache_key, valid);
            let (destination, mapped) =
                chosen.ok_or(HttpsObservationError::MissingObservedHeaders)?;
            Ok(ObservedExternalAddr {
                remote_observer: destination,
                observed_addr: mapped,
                protocol: ObservedTransport::Stun,
            })
        })
    })
}

async fn exchange_and_extract_main_socket_h3<F, Fut>(
    remote: SocketAddr,
    server_name: &str,
    path: &str,
    tls_config: Option<Arc<rustls::ClientConfig>>,
    exchange: F,
) -> Result<ObservedExternalAddr, HttpsObservationError>
where
    F: FnOnce(Vec<u8>, Arc<rustls::ClientConfig>) -> Fut,
    Fut: Future<Output = io::Result<Vec<u8>>>,
{
    let rustls_cfg = prepare_tls_config(tls_config, b"h3")?;
    let authority = format_authority(server_name, remote.port());
    let normalized_path = normalize_path(path)?;
    let request_frame = encode_h3_get_request_frame(&authority, &normalized_path);
    let raw_h3_stream = exchange(request_frame, rustls_cfg)
        .await
        .map_err(map_main_socket_h3_io_err)?;
    try_extract_h3_response(&raw_h3_stream, remote)?
        .ok_or(HttpsObservationError::MissingObservedHeaders)
}

/// Performs a single HTTP/3 (`h3`) HTTPS GET observation directly over the live
/// `iroh` [`iroh::endpoint::RestrictedEndpoint`]'s primary UDP socket.
pub async fn observe_https_udp_h3_on_endpoint(
    endpoint: &iroh::endpoint::RestrictedEndpoint,
    remote: SocketAddr,
    server_name: &str,
    path: &str,
    tls_config: Option<Arc<rustls::ClientConfig>>,
    timeout: Duration,
) -> Result<ObservedExternalAddr, HttpsObservationError> {
    exchange_and_extract_main_socket_h3(
        remote,
        server_name,
        path,
        tls_config,
        |request_frame, rustls_cfg| async move {
            endpoint
                .exchange_main_socket_h3(remote, server_name, &request_frame, rustls_cfg, timeout)
                .await
                .map(|resp| resp.raw_h3_stream)
        },
    )
    .await
}

async fn observe_https_udp_h3_via_probe(
    probe: &MainSocketH3ProbeFn,
    remote: SocketAddr,
    server_name: &str,
    path: &str,
    tls_config: Option<Arc<rustls::ClientConfig>>,
    timeout: Duration,
) -> Result<ObservedExternalAddr, HttpsObservationError> {
    exchange_and_extract_main_socket_h3(
        remote,
        server_name,
        path,
        tls_config,
        |request_frame, rustls_cfg| {
            (probe)(
                remote,
                server_name.to_owned(),
                request_frame,
                rustls_cfg,
                timeout,
            )
        },
    )
    .await
}

/// Performs a single HTTP/3 (`h3`) HTTPS GET observation over UDP using a caller-supplied
/// or ephemeral `std::net::UdpSocket`.
pub async fn observe_https_udp_h3(
    remote: SocketAddr,
    server_name: &str,
    path: &str,
    socket: Option<std::net::UdpSocket>,
    tls_config: Option<Arc<rustls::ClientConfig>>,
    timeout: Duration,
) -> Result<ObservedExternalAddr, HttpsObservationError> {
    let udp = match socket {
        Some(std_sock) => {
            std_sock.set_nonblocking(true)?;
            UdpSocket::from_std(std_sock)?
        }
        None => {
            let bind_addr = if remote.is_ipv6() {
                SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
            } else {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
            };
            UdpSocket::bind(bind_addr).await?
        }
    };
    observe_https_udp_h3_on_socket(&udp, remote, server_name, path, tls_config, timeout).await
}

/// Performs a single HTTP/3 (`h3`) HTTPS GET observation over an existing `tokio::net::UdpSocket`.
pub async fn observe_https_udp_h3_on_socket(
    udp: &UdpSocket,
    remote: SocketAddr,
    server_name: &str,
    path: &str,
    tls_config: Option<Arc<rustls::ClientConfig>>,
    timeout: Duration,
) -> Result<ObservedExternalAddr, HttpsObservationError> {
    let rustls_cfg = prepare_tls_config(tls_config, b"h3")?;
    let quic_crypto = NoqRustlsClientConfig::try_from(rustls_cfg)
        .map_err(|err| HttpsObservationError::TlsConfig(err.to_string()))?;

    let mut client_cfg = QuicProtoClientConfig::new(Arc::new(quic_crypto));
    client_cfg.transport_config(Arc::new(QuicProtoTransportConfig::default()));

    let mut endpoint =
        QuicProtoEndpoint::new(Arc::new(QuicProtoEndpointConfig::default()), None, false);
    let now = Instant::now();
    let (ch, mut conn) = endpoint
        .connect(now, client_cfg, remote, server_name)
        .map_err(|err| HttpsObservationError::QuicConnect(err.to_string()))?;

    let authority = format_authority(server_name, remote.port());
    let normalized_path = normalize_path(path)?;
    let request_frame = encode_h3_get_request_frame(&authority, &normalized_path);

    let operation = async {
        let mut tx_buf = Vec::with_capacity(2048);
        let mut rx_buf = vec![0u8; 65535];
        let mut connected = false;
        let mut control_sent = false;
        let mut qpack_enc_sent = false;
        let mut qpack_dec_sent = false;
        let mut req_stream_id: Option<StreamId> = None;
        let mut req_written: usize = 0;
        let mut req_send_finished = false;
        let mut req_response = Vec::new();
        let mut req_recv_finished = false;
        let mut peer_uni_streams: Vec<StreamId> = Vec::new();

        loop {
            while let Some(ev) = conn.poll_endpoint_events() {
                if let Some(conn_ev) = endpoint.handle_event(ch, ev) {
                    conn.handle_event(conn_ev);
                }
            }

            while let Some(ev) = conn.poll() {
                match ev {
                    QuicProtoEvent::Connected => {
                        connected = true;
                    }
                    QuicProtoEvent::Stream(StreamEvent::Opened { dir: Dir::Uni }) => {
                        while let Some(id) = conn.streams().accept(Dir::Uni) {
                            peer_uni_streams.push(id);
                        }
                    }
                    QuicProtoEvent::Stream(StreamEvent::Readable { id }) => {
                        if Some(id) == req_stream_id {
                            if let Ok(mut chunks) = conn.recv_stream(id).read(true) {
                                loop {
                                    match chunks.next(usize::MAX) {
                                        Ok(Some(chunk)) => {
                                            if req_response.len().saturating_add(chunk.bytes.len())
                                                > MAX_H3_RESPONSE_BYTES
                                            {
                                                return Err(HttpsObservationError::Http3Protocol(
                                                    "HTTP/3 response exceeded 64 KiB limit"
                                                        .to_owned(),
                                                ));
                                            }
                                            req_response.extend_from_slice(&chunk.bytes);
                                        }
                                        Ok(None) => {
                                            req_recv_finished = true;
                                            break;
                                        }
                                        Err(ReadError::Blocked) => break,
                                        Err(ReadError::Reset(code)) => {
                                            return Err(HttpsObservationError::Http3Protocol(
                                                format!("request stream reset by peer ({code})"),
                                            ));
                                        }
                                    }
                                }
                                let _ = chunks.finalize();
                            }
                        } else if peer_uni_streams.contains(&id)
                            && let Ok(mut chunks) = conn.recv_stream(id).read(true)
                        {
                            loop {
                                match chunks.next(usize::MAX) {
                                    Ok(Some(_)) => {}
                                    Ok(None) | Err(ReadError::Blocked) => break,
                                    Err(ReadError::Reset(_)) => break,
                                }
                            }
                            let _ = chunks.finalize();
                        }
                    }
                    QuicProtoEvent::ConnectionLost { reason } => {
                        if let Some(observed) =
                            try_extract_h3_response(&req_response, remote)?
                        {
                            return Ok(observed);
                        }
                        return Err(HttpsObservationError::QuicConnectionLost(
                            reason.to_string(),
                        ));
                    }
                    _ => {}
                }
            }

            if connected {
                // Open minimal RFC 9114 unidirectional streams: Control (0x00 + empty SETTINGS),
                // QPACK encoder (0x02), QPACK decoder (0x03). Never finish critical uni streams.
                if !control_sent && let Some(id) = conn.streams().open(Dir::Uni) {
                    let mut control_init = Vec::with_capacity(4);
                    encode_quic_varint(H3_STREAM_TYPE_CONTROL, &mut control_init);
                    encode_quic_varint(H3_FRAME_SETTINGS, &mut control_init);
                    encode_quic_varint(0, &mut control_init);
                    let _ = conn.send_stream(id).write(&control_init);
                    control_sent = true;
                }
                if !qpack_enc_sent && let Some(id) = conn.streams().open(Dir::Uni) {
                    let mut buf = Vec::with_capacity(1);
                    encode_quic_varint(H3_STREAM_TYPE_QPACK_ENCODER, &mut buf);
                    let _ = conn.send_stream(id).write(&buf);
                    qpack_enc_sent = true;
                }
                if !qpack_dec_sent && let Some(id) = conn.streams().open(Dir::Uni) {
                    let mut buf = Vec::with_capacity(1);
                    encode_quic_varint(H3_STREAM_TYPE_QPACK_DECODER, &mut buf);
                    let _ = conn.send_stream(id).write(&buf);
                    qpack_dec_sent = true;
                }
                if req_stream_id.is_none()
                    && let Some(id) = conn.streams().open(Dir::Bi)
                {
                    req_stream_id = Some(id);
                }
                if let Some(id) = req_stream_id
                    && !req_send_finished
                {
                    while req_written < request_frame.len() {
                        match conn.send_stream(id).write(&request_frame[req_written..]) {
                            Ok(n) => req_written += n,
                            Err(WriteError::Blocked) => break,
                            Err(err) => {
                                return Err(HttpsObservationError::Http3Protocol(format!(
                                    "failed to write HTTP/3 request stream: {err}"
                                )));
                            }
                        }
                    }
                    if req_written == request_frame.len() {
                        conn.send_stream(id).finish().map_err(|err| {
                            HttpsObservationError::Http3Protocol(format!(
                                "failed to finish HTTP/3 request stream: {err}"
                            ))
                        })?;
                        req_send_finished = true;
                    }
                }
            }

            // Drain any peer uni stream bytes that arrived alongside Opened.
            for &id in &peer_uni_streams {
                if let Ok(mut chunks) = conn.recv_stream(id).read(true) {
                    loop {
                        match chunks.next(usize::MAX) {
                            Ok(Some(_)) => {}
                            Ok(None) | Err(ReadError::Blocked) | Err(ReadError::Reset(_)) => break,
                        }
                    }
                    let _ = chunks.finalize();
                }
            }

            if let Some(observed) = try_extract_h3_response(&req_response, remote)? {
                conn.close(Instant::now(), VarInt::from_u32(H3_NO_ERROR), Bytes::new());
                let close_now = Instant::now();
                while let Some(transmit) =
                    conn.poll_transmit(close_now, NonZeroUsize::MIN, &mut tx_buf)
                {
                    let _ = udp
                        .send_to(&tx_buf[..transmit.size], transmit.destination)
                        .await;
                    tx_buf.clear();
                }
                return Ok(observed);
            }

            if req_recv_finished {
                return Err(HttpsObservationError::MissingObservedHeaders);
            }

            let tx_now = Instant::now();
            while let Some(transmit) = conn.poll_transmit(tx_now, NonZeroUsize::MIN, &mut tx_buf) {
                udp.send_to(&tx_buf[..transmit.size], transmit.destination)
                    .await?;
                tx_buf.clear();
            }

            let next_timeout = conn.poll_timeout().map(time::Instant::from_std);
            match next_timeout {
                Some(deadline) => {
                    tokio::select! {
                        recv = udp.recv_from(&mut rx_buf) => {
                            let (len, from) = recv?;
                            if SocketAddr::new(from.ip().to_canonical(), from.port())
                                != SocketAddr::new(remote.ip().to_canonical(), remote.port())
                            {
                                continue;
                            }
                            let mut resp_buf = Vec::new();
                            let data = BytesMut::from(&rx_buf[..len]);
                            match endpoint.handle(
                                Instant::now(),
                                FourTuple::new(from, None),
                                None,
                                data,
                                &mut resp_buf,
                            ) {
                                Some(DatagramEvent::ConnectionEvent(_, ev)) => {
                                    conn.handle_event(ev);
                                }
                                Some(DatagramEvent::Response(tx)) => {
                                    let _ = udp.send_to(&resp_buf[..tx.size], tx.destination).await;
                                }
                                _ => {}
                            }
                        }
                        _ = time::sleep_until(deadline) => {
                            conn.handle_timeout(Instant::now());
                        }
                    }
                }
                None => {
                    let (len, from) = udp.recv_from(&mut rx_buf).await?;
                    if SocketAddr::new(from.ip().to_canonical(), from.port())
                        != SocketAddr::new(remote.ip().to_canonical(), remote.port())
                    {
                        continue;
                    }
                    let mut resp_buf = Vec::new();
                    let data = BytesMut::from(&rx_buf[..len]);
                    match endpoint.handle(
                        Instant::now(),
                        FourTuple::new(from, None),
                        None,
                        data,
                        &mut resp_buf,
                    ) {
                        Some(DatagramEvent::ConnectionEvent(_, ev)) => {
                            conn.handle_event(ev);
                        }
                        Some(DatagramEvent::Response(tx)) => {
                            let _ = udp.send_to(&resp_buf[..tx.size], tx.destination).await;
                        }
                        _ => {}
                    }
                }
            }
        }
    };

    time::timeout(timeout, operation)
        .await
        .map_err(|_| HttpsObservationError::Timeout)?
}

// ---------------------------------------------------------------------------
// HTTP/1.1 over TCP observer (using `tokio::net::TcpSocket` + `tokio_rustls`)
// ---------------------------------------------------------------------------

struct PreparedHttp1Request {
    rustls_cfg: Arc<rustls::ClientConfig>,
    tls_server_name: ServerName<'static>,
    request: String,
}

fn prepare_http1_request(
    remote: SocketAddr,
    server_name: &str,
    path: &str,
    tls_config: Option<Arc<rustls::ClientConfig>>,
) -> Result<PreparedHttp1Request, HttpsObservationError> {
    let rustls_cfg = prepare_tls_config(tls_config, b"http/1.1")?;
    let tls_server_name = ServerName::try_from(server_name.to_owned())
        .map_err(|_| HttpsObservationError::InvalidServerName(server_name.to_owned()))?;
    let authority = format_authority(server_name, remote.port());
    let normalized_path = normalize_path(path)?;
    let request = format!(
        "GET {normalized_path} HTTP/1.1\r\nHost: {authority}\r\nUser-Agent: miocube-observer/1\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    );
    Ok(PreparedHttp1Request {
        rustls_cfg,
        tls_server_name,
        request,
    })
}

async fn exchange_http1_on_stream(
    tcp: tokio::net::TcpStream,
    remote: SocketAddr,
    prepared: PreparedHttp1Request,
) -> Result<(ObservedExternalAddr, tokio::net::TcpStream), HttpsObservationError> {
    let connector = TlsConnector::from(prepared.rustls_cfg);
    let mut tls = connector.connect(prepared.tls_server_name, tcp).await?;

    tls.write_all(prepared.request.as_bytes()).await?;
    tls.flush().await?;

    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    loop {
        let n = tls.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        if buf.len().saturating_add(n) > MAX_HTTP1_HEADER_BYTES {
            buf.extend_from_slice(&tmp[..MAX_HTTP1_HEADER_BYTES - buf.len()]);
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if find_http1_header_end(&buf).is_some() {
            break;
        }
    }
    let _ = tls.shutdown().await;
    let observed = parse_http1_observation_response(&buf, remote)?;
    let (tcp, _conn) = tls.into_inner();
    Ok((observed, tcp))
}

/// Performs a single HTTP/1.1 (`http/1.1`) HTTPS GET observation over an already-connected
/// [`tokio::net::TcpStream`], reusing TLS handshake, `GET {normalized_path} HTTP/1.1`
/// request framing, and response header parsing.
pub async fn observe_https_tcp_http1_on_stream(
    tcp: tokio::net::TcpStream,
    remote: SocketAddr,
    server_name: &str,
    path: &str,
    tls_config: Option<Arc<rustls::ClientConfig>>,
    timeout: Duration,
) -> Result<ObservedExternalAddr, HttpsObservationError> {
    let (observed, _stream) = observe_https_tcp_http1_on_stream_retaining(
        tcp,
        remote,
        server_name,
        path,
        tls_config,
        timeout,
    )
    .await?;
    Ok(observed)
}

pub(crate) async fn observe_https_tcp_http1_on_stream_retaining(
    tcp: tokio::net::TcpStream,
    remote: SocketAddr,
    server_name: &str,
    path: &str,
    tls_config: Option<Arc<rustls::ClientConfig>>,
    timeout: Duration,
) -> Result<(ObservedExternalAddr, tokio::net::TcpStream), HttpsObservationError> {
    let prepared = prepare_http1_request(remote, server_name, path, tls_config)?;
    time::timeout(timeout, exchange_http1_on_stream(tcp, remote, prepared))
        .await
        .map_err(|_| HttpsObservationError::Timeout)?
}

/// Performs a single HTTP/1.1 (`http/1.1`) HTTPS GET observation over TCP.
///
/// When `local_bind` is provided, binds the outbound `TcpSocket` with `SO_REUSEADDR`
/// (and `SO_REUSEPORT` on platforms that support it) so TCP NAT mapping can be observed
/// from the same local port as a TCP listener.
pub async fn observe_https_tcp_http1(
    remote: SocketAddr,
    server_name: &str,
    path: &str,
    local_bind: Option<SocketAddr>,
    tls_config: Option<Arc<rustls::ClientConfig>>,
    timeout: Duration,
) -> Result<ObservedExternalAddr, HttpsObservationError> {
    let prepared = prepare_http1_request(remote, server_name, path, tls_config)?;

    let operation = async {
        let socket = if remote.is_ipv4() {
            TcpSocket::new_v4()?
        } else {
            TcpSocket::new_v6()?
        };
        if let Some(local) = local_bind {
            socket.set_reuseaddr(true)?;
            #[cfg(any(
                target_os = "linux",
                target_os = "android",
                target_os = "macos",
                target_os = "ios"
            ))]
            socket.set_reuseport(true)?;
            socket.bind(local)?;
        }
        let tcp = socket.connect(remote).await?;
        let (observed, _stream) = exchange_http1_on_stream(tcp, remote, prepared).await?;
        Ok(observed)
    };

    time::timeout(timeout, operation)
        .await
        .map_err(|_| HttpsObservationError::Timeout)?
}

fn find_http1_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Parses an HTTP/1.1 response header block and extracts `X-Observed-IP`, `X-Observed-Port`,
/// and optional `X-Observed-Protocol` case-insensitively.
pub fn parse_http1_observation_response(
    raw: &[u8],
    remote_observer: SocketAddr,
) -> Result<ObservedExternalAddr, HttpsObservationError> {
    let header_end = find_http1_header_end(raw).ok_or_else(|| {
        HttpsObservationError::Http1Protocol("truncated HTTP/1.1 response header block".to_owned())
    })?;
    let header_bytes = &raw[..header_end];
    let text = std::str::from_utf8(header_bytes)
        .map_err(|err| HttpsObservationError::Http1Protocol(err.to_string()))?;
    let mut lines = text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| HttpsObservationError::Http1Protocol("empty HTTP/1.1 response".to_owned()))?;
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/1.") {
        return Err(HttpsObservationError::Http1Protocol(format!(
            "unexpected HTTP status line: {status_line}"
        )));
    }
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| {
            HttpsObservationError::Http1Protocol(format!("invalid status code: {status_line}"))
        })?;
    if !(200..300).contains(&status) {
        return Err(HttpsObservationError::UnexpectedHttpStatus(status));
    }

    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    extract_observed_addr(&headers, remote_observer, ObservedTransport::TcpHttp1)
}

// ---------------------------------------------------------------------------
// Direct RFC 8489 UDP STUN Binding Request fallback
// ---------------------------------------------------------------------------

async fn observe_udp_stun_on_socket(
    udp: &UdpSocket,
    remote: SocketAddr,
    timeout: Duration,
) -> Result<ObservedExternalAddr, HttpsObservationError> {
    let transaction: [u8; 12] = rand::random();
    let mut request = Vec::with_capacity(20);
    request.extend_from_slice(&[0x00, 0x01, 0x00, 0x00]);
    request.extend_from_slice(&STUN_MAGIC_COOKIE);
    request.extend_from_slice(&transaction);

    let operation = async {
        let mut rx_buf = [0u8; 1500];
        let mut retransmit = time::interval(Duration::from_millis(500));
        let mut sends = 0usize;
        loop {
            tokio::select! {
                _ = retransmit.tick(), if sends < 3 => {
                    udp.send_to(&request, remote).await?;
                    sends += 1;
                }
                recv = udp.recv_from(&mut rx_buf) => {
                    let (len, from) = recv?;
                    if from != remote {
                        continue;
                    }
                    if let Ok(observed_addr) = parse_stun_binding_response(&rx_buf[..len], &transaction) {
                        return Ok(ObservedExternalAddr {
                            remote_observer: remote,
                            observed_addr,
                            protocol: ObservedTransport::Stun,
                        });
                    }
                }
            }
        }
    };

    time::timeout(timeout, operation)
        .await
        .map_err(|_| HttpsObservationError::Timeout)?
}

fn parse_stun_binding_response(
    bytes: &[u8],
    transaction: &[u8; 12],
) -> Result<SocketAddr, HttpsObservationError> {
    if bytes.len() < 20
        || bytes[0..2] != [0x01, 0x01]
        || bytes[4..8] != STUN_MAGIC_COOKIE
        || bytes[8..20] != transaction[..]
    {
        return Err(HttpsObservationError::StunProtocol(
            "invalid STUN Binding response header".to_owned(),
        ));
    }
    let msg_len = u16::from_be_bytes([bytes[2], bytes[3]]) as usize;
    if msg_len > 1024 || msg_len % 4 != 0 || bytes.len() != 20 + msg_len {
        return Err(HttpsObservationError::StunProtocol(
            "invalid STUN Binding response length".to_owned(),
        ));
    }
    let mut offset = 20usize;
    let mut mapped: Option<SocketAddr> = None;
    let mut legacy_mapped: Option<SocketAddr> = None;
    while offset + 4 <= bytes.len() {
        let kind = u16::from_be_bytes([bytes[offset], bytes[offset + 1]]);
        let size = u16::from_be_bytes([bytes[offset + 2], bytes[offset + 3]]) as usize;
        let value_start = offset + 4;
        let value_end = value_start + size;
        let next_offset = value_start + ((size + 3) & !3);
        if next_offset > bytes.len() {
            return Err(HttpsObservationError::StunProtocol(
                "truncated STUN attribute".to_owned(),
            ));
        }
        let value = &bytes[value_start..value_end];
        match kind {
            0x0020 if size >= 4 => {
                let port = u16::from_be_bytes([value[2], value[3]]) ^ 0x2112;
                let ip = match (value[1], size) {
                    (1, 8) => Some(IpAddr::V4(Ipv4Addr::from(
                        u32::from_be_bytes([value[4], value[5], value[6], value[7]]) ^ 0x2112_a442,
                    ))),
                    (2, 20) => {
                        let mut octets = [0u8; 16];
                        for i in 0..16 {
                            octets[i] = value[4 + i] ^ bytes[4 + i];
                        }
                        Some(IpAddr::V6(Ipv6Addr::from(octets)))
                    }
                    _ => None,
                };
                if let Some(ip) = ip {
                    let addr = SocketAddr::new(ip.to_canonical(), port);
                    if is_valid_observed_addr(addr) {
                        mapped = Some(addr);
                    }
                }
            }
            0x0001 if size >= 4 => {
                let port = u16::from_be_bytes([value[2], value[3]]);
                let ip = match (value[1], size) {
                    (1, 8) => Some(IpAddr::V4(Ipv4Addr::new(
                        value[4], value[5], value[6], value[7],
                    ))),
                    (2, 20) => {
                        let mut octets = [0u8; 16];
                        octets.copy_from_slice(&value[4..20]);
                        Some(IpAddr::V6(Ipv6Addr::from(octets)))
                    }
                    _ => None,
                };
                if let Some(ip) = ip {
                    let addr = SocketAddr::new(ip.to_canonical(), port);
                    if is_valid_observed_addr(addr) {
                        legacy_mapped = Some(addr);
                    }
                }
            }
            _ => {}
        }
        offset = next_offset;
    }
    mapped.or(legacy_mapped).ok_or_else(|| {
        HttpsObservationError::StunProtocol("missing XOR-MAPPED-ADDRESS".to_owned())
    })
}

// ---------------------------------------------------------------------------
// Ordered, encrypted-first early-stop observation runner
// ---------------------------------------------------------------------------

/// Runs enabled [`ObservationRule`]s strictly in configured priority order, probing up to
/// `config.max_ips_per_rule` distinct resolved Anycast IPs per rule and stopping immediately
/// once `config.sample_target` (default `2`) distinct remote `IpAddr` samples succeed.
///
/// When encrypted HTTPS or QAD observers at higher priority yield 2 distinct remote IP samples,
/// lower-priority plaintext STUN rules are never resolved or contacted (0 STUN packets sent).
pub async fn run_ordered_observation(
    rules: &[ObservationRule],
    config: &OrderedObservationConfig,
) -> Result<OrderedObservationResult, HttpsObservationError> {
    let target = config.sample_target.max(1);
    let max_ips = config.max_ips_per_rule.max(1);

    // Lazily create a single shared UDP socket so sequential UDP probes (HTTP/3 and/or STUN)
    // originate from the exact same local UDP port for accurate Cone vs Symmetric NAT detection.
    let mut shared_udp: Option<UdpSocket> = None;

    let mut samples: Vec<ObservedExternalAddr> = Vec::with_capacity(target);
    let mut records: Vec<RecordedObservationSample> = Vec::with_capacity(target);
    let mut seen_remote_ips: HashSet<IpAddr> = HashSet::with_capacity(target);
    let mut rules_attempted: usize = 0;

    for rule in rules.iter().filter(|r| r.enabled) {
        if samples.len() >= target {
            return Ok(OrderedObservationResult {
                samples,
                records,
                rules_attempted,
                stopped_early: true,
            });
        }

        let default_port = match rule.kind {
            ObservationTransportKind::HttpsObserve => 443,
            ObservationTransportKind::IrohQad => 7842,
            ObservationTransportKind::Stun => 3478,
        };
        let target_urls: Vec<String> = if config.resolver.is_none()
            && rule.kind == ObservationTransportKind::IrohQad
            && miocube_types::network_policy::is_official_iroh_relay_handle(&rule.url)
        {
            miocube_types::network_policy::OFFICIAL_IROH_REGIONAL_RELAY_URLS
                .iter()
                .map(|u| u.trim_end_matches('.').to_owned())
                .collect()
        } else {
            vec![rule.url.clone()]
        };

        rules_attempted += 1;
        for target_url in target_urls {
            let parsed = match parse_observer_url(&target_url, default_port) {
                Ok(parsed) => parsed,
                Err(err) => {
                    tracing::debug!(rule_url = %target_url, %err, "skipping invalid observation rule");
                    continue;
                }
            };

            let resolved = match &config.resolver {
                Some(resolver) => {
                    (resolver)(parsed.host.clone(), parsed.port, config.family).await
                }
                None => {
                    resolve_anycast_addrs(&parsed.host, parsed.port, config.family, max_ips).await
                }
            };
            let Ok(candidates) = resolved else {
                continue;
            };

            let mut distinct_candidates = Vec::with_capacity(max_ips);
            let mut rule_seen_ips = HashSet::with_capacity(max_ips);
            for candidate in candidates {
                let ip = candidate.ip().to_canonical();
                if !config.family.matches_ip(ip) || !is_valid_remote_ip(ip) {
                    continue;
                }
                if rule_seen_ips.insert(ip) {
                    distinct_candidates.push(SocketAddr::new(ip, candidate.port()));
                    if distinct_candidates.len() >= max_ips {
                        break;
                    }
                }
            }

            for remote in distinct_candidates {
                let remote_ip = remote.ip().to_canonical();
                if seen_remote_ips.contains(&remote_ip) {
                    continue;
                }

                let probe_result = match rule.kind {
                    ObservationTransportKind::HttpsObserve => {
                        if config.use_udp_http3 {
                            if let Some(probe) = &config.main_socket_h3 {
                                // Strictly serial across `distinct_candidates` so
                                // dual-Anycast symmetric NAT port delta remains accurate.
                                observe_https_udp_h3_via_probe(
                                    probe,
                                    remote,
                                    &parsed.host,
                                    &parsed.path,
                                    config.tls_config.clone(),
                                    config.probe_timeout,
                                )
                                .await
                            } else {
                                let udp = match &shared_udp {
                                    Some(sock) => sock,
                                    None => {
                                        let bind_addr = config.local_bind.unwrap_or_else(|| {
                                            match config.family {
                                                ObservationAddressFamily::Ipv4 => {
                                                    SocketAddr::new(
                                                        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                                                        0,
                                                    )
                                                }
                                                ObservationAddressFamily::Ipv6 => {
                                                    SocketAddr::new(
                                                        IpAddr::V6(Ipv6Addr::UNSPECIFIED),
                                                        0,
                                                    )
                                                }
                                            }
                                        });
                                        let bound = UdpSocket::bind(bind_addr).await?;
                                        shared_udp.insert(bound)
                                    }
                                };
                                observe_https_udp_h3_on_socket(
                                    udp,
                                    remote,
                                    &parsed.host,
                                    &parsed.path,
                                    config.tls_config.clone(),
                                    config.probe_timeout,
                                )
                                .await
                            }
                        } else {
                            observe_https_tcp_http1(
                                remote,
                                &parsed.host,
                                &parsed.path,
                                config.local_bind,
                                config.tls_config.clone(),
                                config.probe_timeout,
                            )
                            .await
                        }
                    }
                    ObservationTransportKind::IrohQad => match &config.qad_probe {
                        Some(probe) => (probe)(target_url.clone(), remote).await,
                        None => continue,
                    },
                    ObservationTransportKind::Stun => match &config.stun_probe {
                        Some(probe) => (probe)(target_url.clone(), remote).await,
                        None if config.main_socket_h3.is_some() => {
                            // Never bind an ephemeral UDP socket when operating in
                            // main-socket endpoint mode without a main-socket STUN probe.
                            continue;
                        }
                        None => {
                            let udp = match &shared_udp {
                                Some(sock) => sock,
                                None => {
                                    let bind_addr = config.local_bind.unwrap_or_else(|| {
                                        match config.family {
                                            ObservationAddressFamily::Ipv4 => {
                                                SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
                                            }
                                            ObservationAddressFamily::Ipv6 => {
                                                SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
                                            }
                                        }
                                    });
                                    let bound = UdpSocket::bind(bind_addr).await?;
                                    shared_udp.insert(bound)
                                }
                            };
                            observe_udp_stun_on_socket(udp, remote, config.probe_timeout).await
                        }
                    },
                };

                if let Ok(sample) = probe_result
                    && is_valid_observed_addr(sample.observed_addr)
                    && config.family.matches_ip(sample.observed_addr.ip())
                {
                    let canonical_remote = sample.remote_observer.ip().to_canonical();
                    if seen_remote_ips.insert(canonical_remote) {
                        records.push(RecordedObservationSample {
                            kind: rule.kind,
                            url: target_url.clone(),
                            sample: sample.clone(),
                        });
                        samples.push(sample);
                        if samples.len() >= target {
                            return Ok(OrderedObservationResult {
                                samples,
                                records,
                                rules_attempted,
                                stopped_early: true,
                            });
                        }
                    }
                }
            }
        }
    }

    let stopped_early = samples.len() >= target;
    Ok(OrderedObservationResult {
        samples,
        records,
        rules_attempted,
        stopped_early,
    })
}

// ---------------------------------------------------------------------------
// Minimal RFC 9114 HTTP/3 + RFC 9204 QPACK + RFC 7541 Huffman wire codec
// ---------------------------------------------------------------------------

/// Encodes a QUIC / HTTP/3 variable-length integer (RFC 9000 §16).
pub fn encode_quic_varint(val: u64, out: &mut Vec<u8>) {
    if val < (1 << 6) {
        out.push(val as u8);
    } else if val < (1 << 14) {
        let bytes = ((val as u16) | 0x4000).to_be_bytes();
        out.extend_from_slice(&bytes);
    } else if val < (1 << 30) {
        let bytes = ((val as u32) | 0x8000_0000).to_be_bytes();
        out.extend_from_slice(&bytes);
    } else {
        let bytes = (val | 0xc000_0000_0000_0000).to_be_bytes();
        out.extend_from_slice(&bytes);
    }
}

/// Decodes a QUIC / HTTP/3 variable-length integer, returning `Ok(None)` if more bytes are needed.
pub fn decode_quic_varint(input: &[u8]) -> Result<Option<(u64, usize)>, HttpsObservationError> {
    let Some(&first) = input.first() else {
        return Ok(None);
    };
    let len = 1usize << (first >> 6);
    if input.len() < len {
        return Ok(None);
    }
    let mut val = u64::from(first & 0x3f);
    for &b in &input[1..len] {
        val = (val << 8) | u64::from(b);
    }
    Ok(Some((val, len)))
}

/// Encodes an HTTP/3 `HEADERS` frame for `GET https://<authority><path>` using QPACK static table
/// entries and literal strings (Required Insert Count = 0, Delta Base = 0).
pub fn encode_h3_get_request_frame(authority: &str, path: &str) -> Vec<u8> {
    let mut qpack = Vec::with_capacity(32 + authority.len() + path.len());
    // Encoded Field Section Prefix (RFC 9204 §4.5.1): Required Insert Count = 0, Delta Base = 0.
    qpack.push(0x00);
    qpack.push(0x00);
    // :method = GET (QPACK static index 17 -> 1 | T=1 | 17 = 0xD1)
    qpack.push(0xc0 | 17);
    // :scheme = https (QPACK static index 23 -> 1 | T=1 | 23 = 0xD7)
    qpack.push(0xc0 | 23);
    // :authority = <authority> (Literal With Name Ref, static index 0 -> 01 N=0 T=1 0000 = 0x50)
    qpack.push(0x50);
    encode_qpack_literal_string(authority.as_bytes(), false, &mut qpack);
    // :path = <path> (static index 1 when "/", else Literal With Name Ref static index 1 -> 0x51)
    if path == "/" {
        qpack.push(0xc0 | 1);
    } else {
        qpack.push(0x51);
        encode_qpack_literal_string(path.as_bytes(), false, &mut qpack);
    }

    let mut frame = Vec::with_capacity(qpack.len() + 8);
    encode_quic_varint(H3_FRAME_HEADERS, &mut frame);
    encode_quic_varint(qpack.len() as u64, &mut frame);
    frame.extend_from_slice(&qpack);
    frame
}

/// Encodes an HTTP/3 `HEADERS` frame from `(name, value)` header pairs (with optional RFC 7541
/// Huffman string encoding). Useful for tests and mock HTTP/3 servers.
pub fn encode_h3_headers_frame(headers: &[(&str, &str)], use_huffman: bool) -> Vec<u8> {
    let mut qpack = Vec::with_capacity(64);
    qpack.push(0x00); // Required Insert Count = 0
    qpack.push(0x00); // Delta Base = 0
    for &(name, value) in headers {
        let lower_name = name.to_ascii_lowercase();
        if let Some(idx) = QPACK_STATIC_TABLE
            .iter()
            .position(|&(n, v)| n == lower_name && v == value)
        {
            encode_qpack_prefix_int(0xc0, 6, idx as u64, &mut qpack);
        } else if let Some(idx) = QPACK_STATIC_TABLE.iter().position(|&(n, _)| n == lower_name) {
            encode_qpack_prefix_int(0x50, 4, idx as u64, &mut qpack);
            encode_qpack_literal_string(value.as_bytes(), use_huffman, &mut qpack);
        } else {
            // RFC 9204 §4.5.6: 0 0 1 N=0 H NameLen(3+)
            let name_bytes = if use_huffman {
                qpack_huffman_encode(lower_name.as_bytes())
            } else {
                lower_name.into_bytes()
            };
            let prefix_byte = if use_huffman { 0x28 } else { 0x20 };
            encode_qpack_prefix_int(prefix_byte, 3, name_bytes.len() as u64, &mut qpack);
            qpack.extend_from_slice(&name_bytes);
            encode_qpack_literal_string(value.as_bytes(), use_huffman, &mut qpack);
        }
    }

    let mut frame = Vec::with_capacity(qpack.len() + 8);
    encode_quic_varint(H3_FRAME_HEADERS, &mut frame);
    encode_quic_varint(qpack.len() as u64, &mut frame);
    frame.extend_from_slice(&qpack);
    frame
}

fn encode_qpack_prefix_int(first_byte_bits: u8, prefix_bits: u8, value: u64, out: &mut Vec<u8>) {
    let max_prefix = (1u64 << prefix_bits) - 1;
    if value < max_prefix {
        out.push(first_byte_bits | (value as u8));
    } else {
        out.push(first_byte_bits | (max_prefix as u8));
        let mut rem = value - max_prefix;
        while rem >= 128 {
            out.push(((rem & 0x7f) as u8) | 0x80);
            rem >>= 7;
        }
        out.push(rem as u8);
    }
}

fn decode_qpack_prefix_int(
    input: &[u8],
    offset: &mut usize,
    prefix_bits: u8,
) -> Result<u64, HttpsObservationError> {
    if *offset >= input.len() {
        return Err(HttpsObservationError::QpackDecode(
            "unexpected EOF decoding QPACK integer".to_owned(),
        ));
    }
    let max_prefix = (1u64 << prefix_bits) - 1;
    let first = u64::from(input[*offset]) & max_prefix;
    *offset += 1;
    if first < max_prefix {
        return Ok(first);
    }
    let mut value = first;
    let mut shift = 0u32;
    loop {
        if *offset >= input.len() {
            return Err(HttpsObservationError::QpackDecode(
                "truncated multi-byte QPACK integer".to_owned(),
            ));
        }
        let byte = input[*offset];
        *offset += 1;
        if shift >= 63 {
            return Err(HttpsObservationError::QpackDecode(
                "QPACK integer overflow".to_owned(),
            ));
        }
        let add = u64::from(byte & 0x7f)
            .checked_shl(shift)
            .ok_or_else(|| HttpsObservationError::QpackDecode("QPACK integer overflow".to_owned()))?;
        value = value
            .checked_add(add)
            .ok_or_else(|| HttpsObservationError::QpackDecode("QPACK integer overflow".to_owned()))?;
        if (byte & 0x80) == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}

fn encode_qpack_literal_string(raw: &[u8], use_huffman: bool, out: &mut Vec<u8>) {
    if use_huffman {
        let encoded = qpack_huffman_encode(raw);
        encode_qpack_prefix_int(0x80, 7, encoded.len() as u64, out);
        out.extend_from_slice(&encoded);
    } else {
        encode_qpack_prefix_int(0x00, 7, raw.len() as u64, out);
        out.extend_from_slice(raw);
    }
}

fn decode_qpack_string(
    input: &[u8],
    offset: &mut usize,
    huffman_bit_mask: u8,
    prefix_bits: u8,
) -> Result<String, HttpsObservationError> {
    if *offset >= input.len() {
        return Err(HttpsObservationError::QpackDecode(
            "unexpected EOF decoding QPACK string".to_owned(),
        ));
    }
    let huffman = (input[*offset] & huffman_bit_mask) != 0;
    let len = decode_qpack_prefix_int(input, offset, prefix_bits)? as usize;
    if input.len().saturating_sub(*offset) < len {
        return Err(HttpsObservationError::QpackDecode(
            "truncated QPACK string payload".to_owned(),
        ));
    }
    let slice = &input[*offset..*offset + len];
    *offset += len;
    let decoded = if huffman {
        qpack_huffman_decode(slice)?
    } else {
        slice.to_vec()
    };
    String::from_utf8(decoded)
        .map_err(|err| HttpsObservationError::QpackDecode(format!("non-UTF-8 header: {err}")))
}

/// Decodes a static-table QPACK Field Section (RFC 9204 §4.5) into `(name, value)` pairs.
pub fn decode_qpack_field_section(
    payload: &[u8],
) -> Result<Vec<(String, String)>, HttpsObservationError> {
    let mut offset = 0usize;
    let required_insert_count = decode_qpack_prefix_int(payload, &mut offset, 8)?;
    let _delta_base = decode_qpack_prefix_int(payload, &mut offset, 7)?;
    if required_insert_count != 0 {
        return Err(HttpsObservationError::QpackDecode(
            "server used QPACK dynamic table despite max capacity 0".to_owned(),
        ));
    }

    let mut headers = Vec::new();
    while offset < payload.len() {
        let first = payload[offset];
        if (first & 0x80) != 0 {
            // §4.5.2 Indexed Field Line: 1 | T | Index(6+)
            let is_static = (first & 0x40) != 0;
            let idx = decode_qpack_prefix_int(payload, &mut offset, 6)? as usize;
            if !is_static {
                return Err(HttpsObservationError::QpackDecode(
                    "dynamic indexed field line not supported".to_owned(),
                ));
            }
            let &(name, value) = QPACK_STATIC_TABLE.get(idx).ok_or_else(|| {
                HttpsObservationError::QpackDecode(format!("invalid QPACK static index {idx}"))
            })?;
            headers.push((name.to_owned(), value.to_owned()));
        } else if (first & 0xc0) == 0x40 {
            // §4.5.4 Literal Field Line With Name Reference: 0 1 N T NameIndex(4+)
            let is_static = (first & 0x10) != 0;
            let idx = decode_qpack_prefix_int(payload, &mut offset, 4)? as usize;
            if !is_static {
                return Err(HttpsObservationError::QpackDecode(
                    "dynamic name reference not supported".to_owned(),
                ));
            }
            let &(name, _) = QPACK_STATIC_TABLE.get(idx).ok_or_else(|| {
                HttpsObservationError::QpackDecode(format!("invalid QPACK static index {idx}"))
            })?;
            let value = decode_qpack_string(payload, &mut offset, 0x80, 7)?;
            headers.push((name.to_owned(), value));
        } else if (first & 0xe0) == 0x20 {
            // §4.5.6 Literal Field Line With Literal Name: 0 0 1 N H NameLen(3+)
            let name = decode_qpack_string(payload, &mut offset, 0x08, 3)?;
            let value = decode_qpack_string(payload, &mut offset, 0x80, 7)?;
            headers.push((name, value));
        } else {
            // §4.5.3 / §4.5.5 Post-Base dynamic references
            return Err(HttpsObservationError::QpackDecode(
                "QPACK post-base dynamic table reference not supported".to_owned(),
            ));
        }
    }
    Ok(headers)
}

fn try_extract_h3_response(
    buf: &[u8],
    remote_observer: SocketAddr,
) -> Result<Option<ObservedExternalAddr>, HttpsObservationError> {
    let mut offset = 0usize;
    while offset < buf.len() {
        let Some((frame_type, type_len)) = decode_quic_varint(&buf[offset..])? else {
            return Ok(None);
        };
        let Some((frame_len, len_len)) = decode_quic_varint(&buf[offset + type_len..])? else {
            return Ok(None);
        };
        let payload_start = offset + type_len + len_len;
        let payload_len = frame_len as usize;
        let Some(payload_end) = payload_start.checked_add(payload_len) else {
            return Err(HttpsObservationError::Http3Protocol(
                "HTTP/3 frame length overflow".to_owned(),
            ));
        };
        if payload_end > buf.len() {
            return Ok(None);
        }
        let payload = &buf[payload_start..payload_end];
        offset = payload_end;

        if frame_type == H3_FRAME_HEADERS {
            let headers = decode_qpack_field_section(payload)?;
            if let Some(status_str) = headers
                .iter()
                .find(|(k, _)| k == ":status")
                .map(|(_, v)| v.as_str())
            {
                let status: u16 = status_str.parse().map_err(|_| {
                    HttpsObservationError::Http3Protocol(format!(
                        "invalid HTTP/3 :status `{status_str}`"
                    ))
                })?;
                if (100..200).contains(&status) {
                    continue;
                }
                if !(200..300).contains(&status) {
                    return Err(HttpsObservationError::UnexpectedHttpStatus(status));
                }
            }
            return Ok(Some(extract_observed_addr(
                &headers,
                remote_observer,
                ObservedTransport::UdpHttp3,
            )?));
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// RFC 7541 Appendix B Huffman Codec (canonical table verified against RFC 7541)
// ---------------------------------------------------------------------------

const HUFFMAN_BIT_LENGTHS: [u8; 257] = [
    // 0..15
    13, 23, 28, 28, 28, 28, 28, 28, 28, 24, 30, 28, 28, 30, 28, 28,
    // 16..31
    28, 28, 28, 28, 28, 28, 30, 28, 28, 28, 28, 28, 28, 28, 28, 28,
    // 32..47
    6, 10, 10, 12, 13, 6, 8, 11, 10, 10, 8, 11, 8, 6, 6, 6,
    // 48..63
    5, 5, 5, 6, 6, 6, 6, 6, 6, 6, 7, 8, 15, 6, 12, 10,
    // 64..79
    13, 6, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7,
    // 80..95
    7, 7, 7, 7, 7, 7, 7, 7, 8, 7, 8, 13, 19, 13, 14, 6,
    // 96..111
    15, 5, 6, 5, 6, 5, 6, 6, 6, 5, 7, 7, 6, 6, 6, 5,
    // 112..127
    6, 7, 6, 5, 5, 6, 7, 7, 7, 7, 7, 15, 11, 14, 13, 28,
    // 128..143
    20, 22, 20, 20, 22, 22, 22, 23, 22, 23, 23, 23, 23, 23, 24, 23,
    // 144..159
    24, 24, 22, 23, 24, 23, 23, 23, 23, 21, 22, 23, 22, 23, 23, 24,
    // 160..175
    22, 21, 20, 22, 22, 23, 23, 21, 23, 22, 22, 24, 21, 22, 23, 23,
    // 176..191
    21, 21, 22, 21, 23, 22, 23, 23, 20, 22, 22, 22, 23, 22, 22, 23,
    // 192..207
    26, 26, 20, 19, 22, 23, 22, 25, 26, 26, 26, 27, 27, 26, 24, 25,
    // 208..223
    19, 21, 26, 27, 27, 26, 27, 24, 21, 21, 26, 26, 28, 27, 27, 27,
    // 224..239
    20, 24, 20, 21, 22, 21, 21, 23, 22, 22, 25, 25, 24, 24, 26, 23,
    // 240..255
    26, 27, 26, 26, 27, 27, 27, 27, 27, 28, 27, 27, 27, 27, 27, 26,
    // 256 = EOS
    30,
];

#[derive(Debug, Clone, Copy)]
struct HuffmanTrieNode {
    left: u16,
    right: u16,
    symbol: i16,
}

struct HuffmanTables {
    codes: [u32; 257],
    trie: Vec<HuffmanTrieNode>,
}

fn huffman_tables() -> &'static HuffmanTables {
    static TABLES: OnceLock<HuffmanTables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut codes = [0u32; 257];
        let mut code = 0u32;
        let mut prev_len = 0u8;
        for length in 1u8..=30 {
            for (sym, &bit_len) in HUFFMAN_BIT_LENGTHS.iter().enumerate() {
                if bit_len == length {
                    if prev_len > 0 {
                        code = (code + 1) << (length - prev_len);
                    }
                    codes[sym] = code;
                    prev_len = length;
                }
            }
        }

        let mut trie = vec![HuffmanTrieNode {
            left: 0,
            right: 0,
            symbol: -1,
        }];
        for sym in 0usize..257 {
            let bit_len = HUFFMAN_BIT_LENGTHS[sym];
            let sym_code = codes[sym];
            let mut node_idx = 0usize;
            for shift in (0..bit_len).rev() {
                let bit = (sym_code >> shift) & 1;
                let next = if bit == 0 {
                    trie[node_idx].left
                } else {
                    trie[node_idx].right
                };
                if next == 0 {
                    let new_idx = trie.len() as u16;
                    trie.push(HuffmanTrieNode {
                        left: 0,
                        right: 0,
                        symbol: -1,
                    });
                    if bit == 0 {
                        trie[node_idx].left = new_idx;
                    } else {
                        trie[node_idx].right = new_idx;
                    }
                    node_idx = new_idx as usize;
                } else {
                    node_idx = next as usize;
                }
            }
            trie[node_idx].symbol = sym as i16;
        }
        HuffmanTables { codes, trie }
    })
}

/// Encodes `input` bytes using the RFC 7541 Appendix B Huffman code table.
pub fn qpack_huffman_encode(input: &[u8]) -> Vec<u8> {
    let tables = huffman_tables();
    let mut out = Vec::with_capacity(input.len());
    let mut acc: u64 = 0;
    let mut nbits: u32 = 0;
    for &b in input {
        let idx = usize::from(b);
        let len = u32::from(HUFFMAN_BIT_LENGTHS[idx]);
        let code = u64::from(tables.codes[idx]);
        acc = (acc << len) | code;
        nbits += len;
        while nbits >= 8 {
            nbits -= 8;
            out.push(((acc >> nbits) & 0xff) as u8);
            acc &= (1u64 << nbits) - 1;
        }
    }
    if nbits > 0 {
        let pad = 8 - nbits;
        out.push((((acc << pad) | ((1u64 << pad) - 1)) & 0xff) as u8);
    }
    out
}

/// Decodes an RFC 7541 Appendix B Huffman-encoded byte slice, validating EOS/padding per §5.2.
pub fn qpack_huffman_decode(encoded: &[u8]) -> Result<Vec<u8>, HttpsObservationError> {
    let trie = &huffman_tables().trie;
    let mut out = Vec::with_capacity(encoded.len() * 2);
    let mut node_idx = 0usize;
    let mut bits_since_symbol = 0u8;
    let mut trailing_all_ones = true;

    for &byte in encoded {
        for shift in (0..8).rev() {
            let bit = (byte >> shift) & 1;
            let next = if bit == 0 {
                trie[node_idx].left
            } else {
                trie[node_idx].right
            };
            if next == 0 {
                return Err(HttpsObservationError::QpackDecode(
                    "invalid Huffman code sequence".to_owned(),
                ));
            }
            node_idx = next as usize;
            bits_since_symbol = bits_since_symbol.saturating_add(1);
            trailing_all_ones &= bit == 1;

            let sym = trie[node_idx].symbol;
            if sym >= 0 {
                if sym == 256 {
                    return Err(HttpsObservationError::QpackDecode(
                        "unexpected Huffman EOS symbol".to_owned(),
                    ));
                }
                out.push(sym as u8);
                node_idx = 0;
                bits_since_symbol = 0;
                trailing_all_ones = true;
            }
        }
    }

    if bits_since_symbol > 7 || !trailing_all_ones {
        return Err(HttpsObservationError::QpackDecode(
            "invalid Huffman trailing padding".to_owned(),
        ));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Complete RFC 9204 Appendix A QPACK Static Table (indices 0..=98)
// ---------------------------------------------------------------------------

const QPACK_STATIC_TABLE: [(&str, &str); 99] = [
    (":authority", ""),
    (":path", "/"),
    ("age", "0"),
    ("content-disposition", ""),
    ("content-length", "0"),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("referer", ""),
    ("set-cookie", ""),
    (":method", "CONNECT"),
    (":method", "DELETE"),
    (":method", "GET"),
    (":method", "HEAD"),
    (":method", "OPTIONS"),
    (":method", "POST"),
    (":method", "PUT"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "103"),
    (":status", "200"),
    (":status", "304"),
    (":status", "404"),
    (":status", "503"),
    ("accept", "*/*"),
    ("accept", "application/dns-message"),
    ("accept-encoding", "gzip, deflate, br"),
    ("accept-ranges", "bytes"),
    ("access-control-allow-headers", "cache-control"),
    ("access-control-allow-headers", "content-type"),
    ("access-control-allow-origin", "*"),
    ("cache-control", "max-age=0"),
    ("cache-control", "max-age=2592000"),
    ("cache-control", "max-age=604800"),
    ("cache-control", "no-cache"),
    ("cache-control", "no-store"),
    ("cache-control", "public, max-age=31536000"),
    ("content-encoding", "br"),
    ("content-encoding", "gzip"),
    ("content-type", "application/dns-message"),
    ("content-type", "application/javascript"),
    ("content-type", "application/json"),
    ("content-type", "application/x-www-form-urlencoded"),
    ("content-type", "image/gif"),
    ("content-type", "image/jpeg"),
    ("content-type", "image/png"),
    ("content-type", "text/css"),
    ("content-type", "text/html; charset=utf-8"),
    ("content-type", "text/plain"),
    ("content-type", "text/plain;charset=utf-8"),
    ("range", "bytes=0-"),
    ("strict-transport-security", "max-age=31536000"),
    ("strict-transport-security", "max-age=31536000; includesubdomains"),
    ("strict-transport-security", "max-age=31536000; includesubdomains; preload"),
    ("vary", "accept-encoding"),
    ("vary", "origin"),
    ("x-content-type-options", "nosniff"),
    ("x-xss-protection", "1; mode=block"),
    (":status", "100"),
    (":status", "204"),
    (":status", "206"),
    (":status", "302"),
    (":status", "400"),
    (":status", "403"),
    (":status", "421"),
    (":status", "425"),
    (":status", "500"),
    ("accept-language", ""),
    ("access-control-allow-credentials", "FALSE"),
    ("access-control-allow-credentials", "TRUE"),
    ("access-control-allow-headers", "*"),
    ("access-control-allow-methods", "get"),
    ("access-control-allow-methods", "get, post, options"),
    ("access-control-allow-methods", "options"),
    ("access-control-expose-headers", "content-length"),
    ("access-control-request-headers", "content-type"),
    ("access-control-request-method", "get"),
    ("access-control-request-method", "post"),
    ("alt-svc", "clear"),
    ("authorization", ""),
    ("content-security-policy", "script-src 'none'; object-src 'none'; base-uri 'none'"),
    ("early-data", "1"),
    ("expect-ct", ""),
    ("forwarded", ""),
    ("if-range", ""),
    ("origin", ""),
    ("purpose", "prefetch"),
    ("server", ""),
    ("timing-allow-origin", "*"),
    ("upgrade-insecure-requests", "1"),
    ("user-agent", ""),
    ("x-forwarded-for", ""),
    ("x-frame-options", "deny"),
    ("x-frame-options", "sameorigin"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn huffman_matches_rfc7541_official_vectors() {
        let vectors: &[(&[u8], &str)] = &[
            (b"www.example.com", "f1e3c2e5f23a6ba0ab90f4ff"),
            (b"no-cache", "a8eb10649cbf"),
            (b"custom-key", "25a849e95ba97d7f"),
            (b"custom-value", "25a849e95bb8e8b4bf"),
            (b"302", "6402"),
            (b"private", "aec3771a4b"),
            (b"Mon, 21 Oct 2013 20:13:21 GMT", "d07abe941054d444a8200595040b8166e082a62d1bff"),
            (b"https://www.example.com", "9d29ad171863c78f0b97c8e9ae82ae43d3"),
            (b"gzip", "9bd9ab"),
        ];
        for &(raw, expected_hex) in vectors {
            let encoded = qpack_huffman_encode(raw);
            assert_eq!(hex::encode(&encoded), expected_hex);
            let decoded = qpack_huffman_decode(&encoded).unwrap();
            assert_eq!(decoded, raw);
        }
        // Invalid non-1 padding bit must be rejected.
        let mut bad = qpack_huffman_encode(b"a");
        if let Some(last) = bad.last_mut() {
            *last &= 0xfe;
        }
        assert!(qpack_huffman_decode(&bad).is_err());
    }

    #[test]
    fn qpack_headers_round_trip_plain_and_huffman() {
        for use_huffman in [false, true] {
            let frame = encode_h3_headers_frame(
                &[
                    (":status", "200"),
                    ("server", "cloudflare"),
                    ("x-observed-ip", "203.0.113.42"),
                    ("x-observed-port", "51820"),
                    ("x-observed-protocol", "HTTP/3"),
                ],
                use_huffman,
            );
            let remote: SocketAddr = "104.21.40.101:443".parse().unwrap();
            let observed = try_extract_h3_response(&frame, remote)
                .unwrap()
                .expect("headers frame decoded");
            assert_eq!(observed.remote_observer, remote);
            assert_eq!(
                observed.observed_addr,
                "203.0.113.42:51820".parse::<SocketAddr>().unwrap()
            );
            assert_eq!(observed.protocol, ObservedTransport::UdpHttp3);
        }
    }

    #[test]
    fn nat_classification_deduplicates_same_remote_ip() {
        let same_ip_twice = vec![
            ObservedExternalAddr {
                remote_observer: "104.21.40.101:443".parse().unwrap(),
                observed_addr: "198.51.100.1:41000".parse().unwrap(),
                protocol: ObservedTransport::UdpHttp3,
            },
            ObservedExternalAddr {
                remote_observer: "104.21.40.101:3478".parse().unwrap(),
                observed_addr: "198.51.100.1:41000".parse().unwrap(),
                protocol: ObservedTransport::Stun,
            },
        ];
        assert_eq!(classify_observed_nat(&same_ip_twice, &[]), None);

        let distinct_cone = vec![
            ObservedExternalAddr {
                remote_observer: "104.21.40.101:443".parse().unwrap(),
                observed_addr: "198.51.100.1:41000".parse().unwrap(),
                protocol: ObservedTransport::UdpHttp3,
            },
            ObservedExternalAddr {
                remote_observer: "172.67.184.88:443".parse().unwrap(),
                observed_addr: "198.51.100.1:41000".parse().unwrap(),
                protocol: ObservedTransport::UdpHttp3,
            },
        ];
        let cone = classify_observed_nat(&distinct_cone, &[]).unwrap();
        assert_eq!(cone.nat_type, crate::nat_selector::NatType::Easy);

        let distinct_symmetric = vec![
            ObservedExternalAddr {
                remote_observer: "104.21.40.101:443".parse().unwrap(),
                observed_addr: "198.51.100.1:41000".parse().unwrap(),
                protocol: ObservedTransport::UdpHttp3,
            },
            ObservedExternalAddr {
                remote_observer: "172.67.184.88:443".parse().unwrap(),
                observed_addr: "198.51.100.1:41002".parse().unwrap(),
                protocol: ObservedTransport::UdpHttp3,
            },
        ];
        let sym = classify_observed_nat(&distinct_symmetric, &[]).unwrap();
        assert_eq!(sym.nat_type, crate::nat_selector::NatType::Hard);
        assert_eq!(sym.ports_difference, 2);
    }

    #[test]
    fn root_and_empty_paths_normalize_to_observe_txt_while_custom_paths_preserved() {
        assert_eq!(normalize_path("").unwrap(), "/observe.txt");
        assert_eq!(normalize_path("   ").unwrap(), "/observe.txt");
        assert_eq!(normalize_path("/").unwrap(), "/observe.txt");
        assert_eq!(normalize_path("/observe.txt").unwrap(), "/observe.txt");
        assert_eq!(normalize_path("/custom/obs").unwrap(), "/custom/obs");
        assert_eq!(normalize_path("custom/obs").unwrap(), "/custom/obs");
        assert!(normalize_path("/bad\r\npath").is_err());

        let official_bare = parse_observer_url("https://observe.jasper1024.com", 443).unwrap();
        assert_eq!(official_bare.host, "observe.jasper1024.com");
        assert_eq!(official_bare.port, 443);
        assert_eq!(official_bare.path, "/observe.txt");

        let official_slash = parse_observer_url("https://observe.jasper1024.com/", 443).unwrap();
        assert_eq!(official_slash.path, "/observe.txt");

        let custom_bare = parse_observer_url("https://obs.custom.example", 443).unwrap();
        assert_eq!(custom_bare.host, "obs.custom.example");
        assert_eq!(custom_bare.port, 443);
        assert_eq!(custom_bare.path, "/observe.txt");

        let custom_slash = parse_observer_url("https://obs.custom.example/", 443).unwrap();
        assert_eq!(custom_slash.path, "/observe.txt");

        let custom_explicit =
            parse_observer_url("https://obs.custom.example:8443/custom/obs", 443).unwrap();
        assert_eq!(custom_explicit.host, "obs.custom.example");
        assert_eq!(custom_explicit.port, 8443);
        assert_eq!(custom_explicit.path, "/custom/obs");

        let official_custom =
            parse_observer_url("https://observe.jasper1024.com/custom/obs", 443).unwrap();
        assert_eq!(official_custom.path, "/custom/obs");
    }

    #[tokio::test]
    async fn ordered_observation_follows_arbitrary_table_order_and_skips_ephemeral_stun_in_main_socket_mode() {
        let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        let resolver: ResolveFn = Arc::new(|host, port, family| {
            Box::pin(async move {
                let addrs: Vec<SocketAddr> = match (host.as_str(), family) {
                    ("obs.example", ObservationAddressFamily::Ipv4) => vec![
                        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)), port),
                        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 2)), port),
                    ],
                    ("qad.example", ObservationAddressFamily::Ipv4) => vec![
                        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)), port),
                        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 11)), port),
                    ],
                    ("stun.example", ObservationAddressFamily::Ipv4) => vec![
                        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20)), port),
                        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 21)), port),
                    ],
                    ("obs.example", ObservationAddressFamily::Ipv6) => vec![
                        SocketAddr::new(
                            IpAddr::V6("2001:db8:1::1".parse::<Ipv6Addr>().unwrap()),
                            port,
                        ),
                        SocketAddr::new(
                            IpAddr::V6("2001:db8:1::2".parse::<Ipv6Addr>().unwrap()),
                            port,
                        ),
                    ],
                    _ => Vec::new(),
                };
                Ok(addrs)
            })
        });

        // Case 1: Stun > IrohQad > HttpsObserve — STUN is #1 and stops early after 2 distinct IPs
        // without touching IrohQad or HttpsObserve.
        let log_qad = Arc::clone(&log);
        let log_stun = Arc::clone(&log);
        let cfg_stun_first = OrderedObservationConfig {
            family: ObservationAddressFamily::Ipv4,
            resolver: Some(Arc::clone(&resolver)),
            qad_probe: Some(Arc::new(move |url, remote| {
                let log_qad = Arc::clone(&log_qad);
                Box::pin(async move {
                    log_qad.lock().unwrap().push(format!("qad:{url}:{remote}"));
                    Ok(ObservedExternalAddr {
                        remote_observer: remote,
                        observed_addr: "198.51.100.99:51000".parse().unwrap(),
                        protocol: ObservedTransport::IrohQad,
                    })
                })
            })),
            stun_probe: Some(Arc::new(move |url, remote| {
                let log_stun = Arc::clone(&log_stun);
                Box::pin(async move {
                    log_stun.lock().unwrap().push(format!("stun:{url}:{remote}"));
                    Ok(ObservedExternalAddr {
                        remote_observer: remote,
                        observed_addr: "198.51.100.99:51000".parse().unwrap(),
                        protocol: ObservedTransport::Stun,
                    })
                })
            })),
            ..OrderedObservationConfig::default()
        };
        let rules_stun_first = vec![
            ObservationRule {
                kind: ObservationTransportKind::Stun,
                url: "stun://stun.example:3478".into(),
                enabled: true,
            },
            ObservationRule {
                kind: ObservationTransportKind::IrohQad,
                url: "https://qad.example".into(),
                enabled: true,
            },
            ObservationRule {
                kind: ObservationTransportKind::HttpsObserve,
                url: "https://obs.example".into(),
                enabled: true,
            },
        ];
        let res = run_ordered_observation(&rules_stun_first, &cfg_stun_first)
            .await
            .unwrap();
        assert!(res.stopped_early);
        assert_eq!(res.rules_attempted, 1);
        assert_eq!(res.samples.len(), 2);
        assert_eq!(res.records.len(), 2);
        assert!(res
            .records
            .iter()
            .all(|r| r.url == "stun://stun.example:3478"
                && r.sample.protocol == ObservedTransport::Stun));
        assert_eq!(log.lock().unwrap().len(), 2);
        assert!(log.lock().unwrap().iter().all(|s| s.starts_with("stun:")));

        // Case 2: IrohQad > Stun where IrohQad yields 1 sample and Stun fills the 2nd.
        log.lock().unwrap().clear();
        let log_qad2 = Arc::clone(&log);
        let log_stun2 = Arc::clone(&log);
        let cfg_qad_then_stun = OrderedObservationConfig {
            family: ObservationAddressFamily::Ipv4,
            resolver: Some(Arc::clone(&resolver)),
            qad_probe: Some(Arc::new(move |url, remote| {
                let log_qad2 = Arc::clone(&log_qad2);
                Box::pin(async move {
                    log_qad2.lock().unwrap().push(format!("qad:{url}:{remote}"));
                    if remote.ip() == IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)) {
                        Ok(ObservedExternalAddr {
                            remote_observer: remote,
                            observed_addr: "198.51.100.88:52000".parse().unwrap(),
                            protocol: ObservedTransport::IrohQad,
                        })
                    } else {
                        Err(HttpsObservationError::Timeout)
                    }
                })
            })),
            stun_probe: Some(Arc::new(move |url, remote| {
                let log_stun2 = Arc::clone(&log_stun2);
                Box::pin(async move {
                    log_stun2
                        .lock()
                        .unwrap()
                        .push(format!("stun:{url}:{remote}"));
                    Ok(ObservedExternalAddr {
                        remote_observer: remote,
                        observed_addr: "198.51.100.88:52000".parse().unwrap(),
                        protocol: ObservedTransport::Stun,
                    })
                })
            })),
            ..OrderedObservationConfig::default()
        };
        let rules_qad_then_stun = vec![
            ObservationRule {
                kind: ObservationTransportKind::IrohQad,
                url: "https://qad.example".into(),
                enabled: true,
            },
            ObservationRule {
                kind: ObservationTransportKind::Stun,
                url: "stun://stun.example:3478".into(),
                enabled: true,
            },
        ];
        let res2 = run_ordered_observation(&rules_qad_then_stun, &cfg_qad_then_stun)
            .await
            .unwrap();
        assert!(res2.stopped_early);
        assert_eq!(res2.rules_attempted, 2);
        assert_eq!(res2.records.len(), 2);
        assert_eq!(res2.records[0].sample.protocol, ObservedTransport::IrohQad);
        assert_eq!(res2.records[0].url, "https://qad.example");
        assert_eq!(res2.records[1].sample.protocol, ObservedTransport::Stun);
        assert_eq!(res2.records[1].url, "stun://stun.example:3478");

        // Case 3: Main-socket mode with `stun_probe: None` MUST NOT bind an ephemeral UDP socket.
        let cfg_main_no_stun = OrderedObservationConfig {
            family: ObservationAddressFamily::Ipv4,
            resolver: Some(Arc::clone(&resolver)),
            main_socket_h3: Some(Arc::new(|_, _, _, _, _| {
                Box::pin(async { Err(io::Error::new(io::ErrorKind::Other, "unused")) })
            })),
            stun_probe: None,
            ..OrderedObservationConfig::default()
        };
        let res3 = run_ordered_observation(
            &[ObservationRule {
                kind: ObservationTransportKind::Stun,
                url: "stun://stun.example:3478".into(),
                enabled: true,
            }],
            &cfg_main_no_stun,
        )
        .await
        .unwrap();
        assert!(res3.samples.is_empty());
        assert!(res3.records.is_empty());
    }
}

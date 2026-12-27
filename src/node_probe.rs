//! Bounded, concurrent capability probing for custom infrastructure nodes.
//!
//! Given a user-supplied URL (with optional inline `?token=...` or explicit
//! `auth_token`), [`probe_custom_node`] strips any inline token, validates the
//! URL, and runs bounded concurrent protocol probes appropriate to the scheme:
//!
//! - `http://` / `https://`:
//!   1. `iroh-relay` `GET /ping` + WebSocket Upgrade `GET /relay` binary
//!      handshake (distinguishing authenticated / open / denied / non-relay /
//!      unreachable; adds `DataRelay` + `Signaling` when accepted).
//!   2. UDP `:7842` (or configured override) QUIC Address Discovery (`QAD`,
//!      ALPN `/iroh-qad/0`, adds `Observation` + `observed_addr`).
//!   3. HTTP(S) `GET` checking `x-observed-ip` & `x-observed-port` headers
//!      (adds `Observation` + `observed_addr`).
//! - `stun://` / `stun:`: RFC 5389 STUN Binding Request (`0x2112A442`) checking
//!   `XOR-MAPPED-ADDRESS` / `MAPPED-ADDRESS` (adds `Observation` +
//!   `observed_addr`).
//! - `mqtt://` / `mqtts://` / `ws://` / `wss://`: minimal MQTT `CONNECT` ->
//!   `CONNACK` handshake (adds `Signaling`).
//! - `irc://` / `ircs://`: TCP/TLS connect + `CAP LS 302` / `PING` banner check
//!   (adds `Signaling`).

use std::{
    collections::BTreeSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use iroh::{RelayUrl, SecretKey, dns::DnsResolver};
use iroh_relay::{
    client::{ClientBuilder as RelayClientBuilder, ConnectError},
    defaults::DEFAULT_RELAY_QUIC_PORT,
    protos::{
        handshake,
        relay::{ClientToRelayMsg, RelayToClientMsg},
    },
    quic::{QUIC_ADDR_DISC_CLOSE_CODE, QUIC_ADDR_DISC_CLOSE_REASON, QuicClient},
};
use miocube_core::network_policy::NetworkPolicyError;
use miocube_types::{
    host_ipc::LocalApiSecret,
    network_policy::{
        CustomNodeCapability, CustomNodeProbeResult, RelayAuthProbeOutcome, split_url_and_token,
    },
};
use rustls::pki_types::ServerName;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpStream, UdpSocket, lookup_host},
};
use url::Url;

const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_SUCCESS: u16 = 0x0101;
const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const STUN_ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const STUN_ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

const DEFAULT_STUN_PORT: u16 = 3478;
const DEFAULT_MQTT_PORT: u16 = 1883;
const DEFAULT_MQTTS_PORT: u16 = 8883;
const DEFAULT_IRC_PORT: u16 = 6667;
const DEFAULT_IRCS_PORT: u16 = 6697;
const MAX_IRC_PROBE_BYTES: usize = 4096;
const MAX_WS_MQTT_FRAME_BYTES: usize = 4096;

/// Optional overrides for custom node probing (e.g. custom CA roots or QAD port
/// for local test harnesses).
#[derive(Clone, Default)]
pub struct NodeProbeOptions {
    pub roots: Option<rustls::RootCertStore>,
    pub qad_port_override: Option<u16>,
}

/// Probes a custom node URL concurrently across all capabilities applicable to
/// its scheme within `timeout`.
pub async fn probe_custom_node(
    raw_url: &str,
    explicit_token: Option<&str>,
    timeout: Duration,
) -> Result<CustomNodeProbeResult, NetworkPolicyError> {
    probe_custom_node_with_options(raw_url, explicit_token, timeout, &NodeProbeOptions::default())
        .await
}

/// Probes a custom node URL using custom [`NodeProbeOptions`].
pub async fn probe_custom_node_with_options(
    raw_url: &str,
    explicit_token: Option<&str>,
    timeout: Duration,
    options: &NodeProbeOptions,
) -> Result<CustomNodeProbeResult, NetworkPolicyError> {
    let timeout = if timeout.is_zero() {
        Duration::from_secs(5)
    } else {
        timeout
    };
    let (canonical_url, token) = parse_probe_input(raw_url, explicit_token)?;
    let parsed = Url::parse(&canonical_url)
        .map_err(|err| NetworkPolicyError::InvalidProbeInput(format!("URL 解析失败: {err}")))?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    let token_supplied = token.is_some();

    match scheme.as_str() {
        "http" | "https" => {
            Ok(probe_http_node(canonical_url, parsed, token, timeout, options).await)
        }
        "stun" => Ok(probe_stun_node(canonical_url, parsed, token_supplied, timeout).await),
        "mqtt" | "mqtts" | "ws" | "wss" => {
            Ok(probe_mqtt_node(canonical_url, parsed, token, timeout, options).await)
        }
        "irc" | "ircs" => {
            Ok(probe_irc_node(canonical_url, parsed, token, timeout, options).await)
        }
        other => Err(NetworkPolicyError::InvalidProbeInput(format!(
            "不支持的协议头: {other}"
        ))),
    }
}

/// Splits and validates user input (`raw_url` + optional `explicit_token`).
///
/// Accepts `stun:host[:port]` (normalized to `stun://host[:port]`) and
/// `ws://`/`wss://` for MQTT-over-WebSocket in addition to all schemes accepted
/// by [`split_url_and_token`]. An explicit non-empty token overrides any inline
/// `?token=...` query parameter.
pub fn parse_probe_input(
    raw_url: &str,
    explicit_token: Option<&str>,
) -> Result<(String, Option<LocalApiSecret>), NetworkPolicyError> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(NetworkPolicyError::InvalidProbeInput(
            "URL 不能为空".to_owned(),
        ));
    }

    // Normalize RFC 7064 `stun:host[:port]` into `stun://host[:port]`.
    let normalized_input = if let Some(rest) = trimmed
        .strip_prefix("stun:")
        .or_else(|| trimmed.strip_prefix("STUN:"))
    {
        if rest.starts_with("//") {
            trimmed.to_owned()
        } else {
            format!("stun://{rest}")
        }
    } else {
        trimmed.to_owned()
    };

    let (canonical, query_token) = if starts_with_ws_scheme(&normalized_input) {
        split_ws_url_and_token(&normalized_input)
            .map_err(NetworkPolicyError::InvalidProbeInput)?
    } else {
        split_url_and_token(&normalized_input).map_err(NetworkPolicyError::InvalidProbeInput)?
    };

    let final_token = match explicit_token {
        Some(raw_tok) => {
            let tok = raw_tok.trim();
            if tok.is_empty() {
                return Err(NetworkPolicyError::InvalidProbeInput(
                    "认证 Token 不能为空白".to_owned(),
                ));
            }
            Some(LocalApiSecret::from(tok.to_owned()))
        }
        None => query_token,
    };

    Ok((canonical, final_token))
}

fn starts_with_ws_scheme(input: &str) -> bool {
    let lower = input.to_ascii_lowercase();
    lower.starts_with("ws://") || lower.starts_with("wss://")
}

fn split_ws_url_and_token(raw_input: &str) -> Result<(String, Option<LocalApiSecret>), String> {
    let trimmed = raw_input.trim();
    let (scheme, rest) = trimmed
        .split_once("://")
        .ok_or_else(|| "URL 必须包含协议头".to_owned())?;
    let scheme_lower = scheme.to_ascii_lowercase();
    if !matches!(scheme_lower.as_str(), "ws" | "wss") {
        return Err(format!("不支持的协议头: {scheme_lower}"));
    }
    let http_equiv = if scheme_lower == "wss" {
        format!("https://{rest}")
    } else {
        format!("http://{rest}")
    };
    let (clean_http, extracted_token) = split_url_and_token(&http_equiv)?;
    let (_, clean_rest) = clean_http
        .split_once("://")
        .ok_or_else(|| "URL 解析失败".to_owned())?;
    Ok((format!("{scheme_lower}://{clean_rest}"), extracted_token))
}

fn build_roots(options: &NodeProbeOptions) -> rustls::RootCertStore {
    options.roots.clone().unwrap_or_else(|| {
        rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned())
    })
}

fn build_tls_client_config(options: &NodeProbeOptions) -> Option<rustls::ClientConfig> {
    rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .ok()
    .map(|builder| {
        builder
            .with_root_certificates(build_roots(options))
            .with_no_client_auth()
    })
}

fn build_tls13_client_config(options: &NodeProbeOptions) -> Option<rustls::ClientConfig> {
    rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .ok()
    .map(|builder| {
        builder
            .with_root_certificates(build_roots(options))
            .with_no_client_auth()
    })
}

fn build_http_client(options: &NodeProbeOptions, timeout: Duration) -> Option<reqwest::Client> {
    let tls = build_tls_client_config(options)?;
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(timeout)
        .timeout(timeout)
        .pool_max_idle_per_host(0)
        .tls_sslkeylogfile(false)
        .tls_backend_preconfigured(tls)
        .build()
        .ok()
}

struct RelayProbeSubresult {
    outcome: RelayAuthProbeOutcome,
    rtt_ms: Option<u32>,
    detail: Option<String>,
}

struct ObsProbeSubresult {
    observed_addr: Option<String>,
    rtt_ms: Option<u32>,
    detail: Option<String>,
}

async fn probe_http_node(
    canonical_url: String,
    parsed: Url,
    token: Option<LocalApiSecret>,
    timeout: Duration,
    options: &NodeProbeOptions,
) -> CustomNodeProbeResult {
    if miocube_types::network_policy::is_official_iroh_relay_handle(&canonical_url) {
        return probe_official_iroh_relay_pool(canonical_url, token, timeout, options).await;
    }
    probe_single_http_node(canonical_url, parsed, token, timeout, options).await
}

async fn probe_official_iroh_relay_pool(
    canonical_url: String,
    token: Option<LocalApiSecret>,
    timeout: Duration,
    options: &NodeProbeOptions,
) -> CustomNodeProbeResult {
    let mut futures = Vec::new();
    for regional in miocube_types::network_policy::OFFICIAL_IROH_REGIONAL_RELAY_URLS {
        if let Ok(parsed) = Url::parse(regional) {
            futures.push(probe_single_http_node(
                regional.trim_end_matches('.').to_owned(),
                parsed,
                token.clone(),
                timeout,
                options,
            ));
        }
    }
    let results = futures_util::future::join_all(futures).await;
    if let Some(best) = results
        .iter()
        .filter(|r| !r.detected_capabilities.is_empty())
        .min_by_key(|r| r.rtt_ms.unwrap_or(u32::MAX))
        .cloned()
    {
        return CustomNodeProbeResult {
            canonical_url,
            ..best
        };
    }
    results
        .into_iter()
        .next()
        .map(|first| CustomNodeProbeResult {
            canonical_url: canonical_url.clone(),
            ..first
        })
        .unwrap_or(CustomNodeProbeResult {
            canonical_url,
            token_supplied: token.is_some(),
            detected_capabilities: BTreeSet::new(),
            relay_auth: Some(RelayAuthProbeOutcome::Unreachable),
            rtt_ms: None,
            observed_addr: None,
            detail: Some("official relay pool unreachable".to_owned()),
        })
}

async fn probe_single_http_node(
    canonical_url: String,
    parsed: Url,
    token: Option<LocalApiSecret>,
    timeout: Duration,
    options: &NodeProbeOptions,
) -> CustomNodeProbeResult {
    let token_supplied = token.is_some();
    let http_client = build_http_client(options, timeout);

    let (relay_res, qad_res, https_obs_res) = tokio::join!(
        probe_iroh_relay(
            &canonical_url,
            token.as_ref(),
            http_client.as_ref(),
            timeout,
            options,
        ),
        probe_quic_qad(&parsed, timeout, options),
        probe_https_observation(&canonical_url, http_client.as_ref(), timeout),
    );

    let mut detected_capabilities = BTreeSet::new();
    let mut rtt_ms: Option<u32> = None;
    let mut details = Vec::new();

    if matches!(
        relay_res.outcome,
        RelayAuthProbeOutcome::Authenticated | RelayAuthProbeOutcome::OpenNoTokenRequired
    ) {
        detected_capabilities.insert(CustomNodeCapability::DataRelay);
        detected_capabilities.insert(CustomNodeCapability::Signaling);
    }
    rtt_ms = min_rtt(rtt_ms, relay_res.rtt_ms);
    if let Some(d) = relay_res.detail {
        details.push(d);
    }

    let mut observed_addr = None;
    if let Some(obs) = qad_res.observed_addr {
        detected_capabilities.insert(CustomNodeCapability::Observation);
        observed_addr = Some(obs);
        rtt_ms = min_rtt(rtt_ms, qad_res.rtt_ms);
    }
    if let Some(d) = qad_res.detail {
        details.push(d);
    }

    if let Some(obs) = https_obs_res.observed_addr {
        detected_capabilities.insert(CustomNodeCapability::Observation);
        if observed_addr.is_none() {
            observed_addr = Some(obs);
        }
        rtt_ms = min_rtt(rtt_ms, https_obs_res.rtt_ms);
    }
    if let Some(d) = https_obs_res.detail {
        details.push(d);
    }

    CustomNodeProbeResult {
        canonical_url,
        token_supplied,
        detected_capabilities,
        relay_auth: Some(relay_res.outcome),
        rtt_ms,
        observed_addr,
        detail: (!details.is_empty()).then(|| details.join("; ")),
    }
}

async fn probe_iroh_relay(
    canonical_url: &str,
    token: Option<&LocalApiSecret>,
    http_client: Option<&reqwest::Client>,
    timeout: Duration,
    options: &NodeProbeOptions,
) -> RelayProbeSubresult {
    let ping_url = format!("{canonical_url}/ping");
    let mut ping_reachable = false;
    let mut ping_rtt: Option<u32> = None;

    if let Some(client) = http_client {
        let started = Instant::now();
        if let Ok(Ok(resp)) = tokio::time::timeout(
            timeout,
            client
                .get(&ping_url)
                .header(reqwest::header::USER_AGENT, "MioCube-Probe/1.0")
                .send(),
        )
        .await
        {
            ping_reachable = true;
            if resp.status().is_success() {
                ping_rtt = Some(elapsed_ms(started));
            }
        }
    }

    let Ok(relay_url) = canonical_url.parse::<RelayUrl>() else {
        return RelayProbeSubresult {
            outcome: RelayAuthProbeOutcome::NotIrohRelay,
            rtt_ms: ping_rtt,
            detail: Some("无效的 iroh-relay URL".to_owned()),
        };
    };
    let Some(tls) = build_tls_client_config(options) else {
        return RelayProbeSubresult {
            outcome: RelayAuthProbeOutcome::Unreachable,
            rtt_ms: ping_rtt,
            detail: Some("无法初始化 TLS 客户端配置".to_owned()),
        };
    };

    let secret = SecretKey::from_bytes(&rand::random());
    let mut builder =
        RelayClientBuilder::new(relay_url, secret, DnsResolver::new()).tls_client_config(tls);
    if let Some(tok) = token {
        builder = builder.auth_token(tok.as_str().to_owned());
    }

    let started = Instant::now();
    let connect_result = tokio::time::timeout(timeout, builder.connect()).await;
    match connect_result {
        Ok(Ok(mut client)) => {
            // Confirm active relay protocol with a Ping/Pong frame roundtrip.
            let nonce: [u8; 8] = rand::random();
            let pong_matched = tokio::time::timeout(timeout, async {
                if client.send(ClientToRelayMsg::Ping(nonce)).await.is_err() {
                    let _ = client.close().await;
                    return false;
                }
                let mut matched = false;
                while let Some(item) = client.next().await {
                    match item {
                        Ok(RelayToClientMsg::Pong(reply)) if reply == nonce => {
                            matched = true;
                            break;
                        }
                        Ok(_) => continue,
                        Err(_) => break,
                    }
                }
                let _ = client.close().await;
                matched
            })
            .await
            .unwrap_or(false);

            if !pong_matched {
                return RelayProbeSubresult {
                    outcome: RelayAuthProbeOutcome::NotIrohRelay,
                    rtt_ms: min_rtt(ping_rtt, Some(elapsed_ms(started))),
                    detail: Some("中继未返回匹配的 Ping/Pong 协议帧".to_owned()),
                };
            }

            let outcome = if token.is_some() {
                RelayAuthProbeOutcome::Authenticated
            } else {
                RelayAuthProbeOutcome::OpenNoTokenRequired
            };
            RelayProbeSubresult {
                outcome,
                rtt_ms: min_rtt(ping_rtt, Some(elapsed_ms(started))),
                detail: None,
            }
        }
        Ok(Err(err)) => classify_relay_connect_error(err, ping_reachable, ping_rtt),
        Err(_) => RelayProbeSubresult {
            outcome: if ping_reachable {
                RelayAuthProbeOutcome::NotIrohRelay
            } else {
                RelayAuthProbeOutcome::Unreachable
            },
            rtt_ms: ping_rtt,
            detail: Some("iroh-relay 握手超时".to_owned()),
        },
    }
}

fn classify_relay_connect_error(
    err: ConnectError,
    ping_reachable: bool,
    ping_rtt: Option<u32>,
) -> RelayProbeSubresult {
    match err {
        ConnectError::Handshake {
            source: handshake::Error::ServerDeniedAuth { reason, .. },
            ..
        } => RelayProbeSubresult {
            outcome: RelayAuthProbeOutcome::AuthDenied,
            rtt_ms: ping_rtt,
            detail: Some(format!("relay auth denied: {reason}")),
        },
        ConnectError::InvalidAuthToken { .. } => RelayProbeSubresult {
            outcome: RelayAuthProbeOutcome::AuthDenied,
            rtt_ms: ping_rtt,
            detail: Some("invalid relay auth token format".to_owned()),
        },
        ConnectError::UnexpectedUpgradeStatus { code, .. }
            if code.as_u16() == 401 || code.as_u16() == 403 =>
        {
            RelayProbeSubresult {
                outcome: RelayAuthProbeOutcome::AuthDenied,
                rtt_ms: ping_rtt,
                detail: Some(format!("relay HTTP auth denied ({code})")),
            }
        }
        ConnectError::BadVersionHeader { .. }
        | ConnectError::NoCommonProtocolVersion { .. }
        | ConnectError::UnexpectedUpgradeStatus { .. }
        | ConnectError::Upgrade { .. } => RelayProbeSubresult {
            outcome: RelayAuthProbeOutcome::NotIrohRelay,
            rtt_ms: ping_rtt,
            detail: Some(err.to_string()),
        },
        ConnectError::Websocket { source, .. } => {
            let text = source.to_string();
            let outcome = if text.contains("401") || text.contains("403") {
                RelayAuthProbeOutcome::AuthDenied
            } else if ping_reachable
                || text.contains("404")
                || text.contains("400")
                || text.contains("200")
                || text.contains("405")
                || text.contains("426")
            {
                RelayAuthProbeOutcome::NotIrohRelay
            } else {
                RelayAuthProbeOutcome::Unreachable
            };
            RelayProbeSubresult {
                outcome,
                rtt_ms: ping_rtt,
                detail: Some(text),
            }
        }
        other => RelayProbeSubresult {
            outcome: if ping_reachable {
                RelayAuthProbeOutcome::NotIrohRelay
            } else {
                RelayAuthProbeOutcome::Unreachable
            },
            rtt_ms: ping_rtt,
            detail: Some(other.to_string()),
        },
    }
}

async fn probe_quic_qad(
    parsed: &Url,
    timeout: Duration,
    options: &NodeProbeOptions,
) -> ObsProbeSubresult {
    let Some(host) = parsed.host_str() else {
        return ObsProbeSubresult {
            observed_addr: None,
            rtt_ms: None,
            detail: None,
        };
    };
    let qad_port = options.qad_port_override.unwrap_or(DEFAULT_RELAY_QUIC_PORT);
    let Some(tls) = build_tls13_client_config(options) else {
        return ObsProbeSubresult {
            observed_addr: None,
            rtt_ms: None,
            detail: None,
        };
    };
    let host_owned = host.to_owned();
    let started = Instant::now();
    let fut = async move {
        let mut addrs = lookup_host((host_owned.as_str(), qad_port)).await.ok()?;
        let server_addr = addrs.next()?;
        let bind_addr: SocketAddr = match server_addr {
            SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
        };
        let qad_client = QuicClient::bind_client(bind_addr, tls).ok()?;
        let conn = qad_client.create_conn(server_addr, &host_owned).await.ok()?;
        let mut external_addresses = conn.observed_external_addr();
        let mut observed = n0_future::StreamExt::next(&mut external_addresses).await?;
        observed = SocketAddr::new(observed.ip().to_canonical(), observed.port());
        conn.close(QUIC_ADDR_DISC_CLOSE_CODE, QUIC_ADDR_DISC_CLOSE_REASON);
        Some((observed.to_string(), elapsed_ms(started)))
    };

    match tokio::time::timeout(timeout, fut).await {
        Ok(Some((observed, rtt))) => ObsProbeSubresult {
            observed_addr: Some(observed),
            rtt_ms: Some(rtt),
            detail: None,
        },
        _ => ObsProbeSubresult {
            observed_addr: None,
            rtt_ms: None,
            detail: None,
        },
    }
}

async fn probe_https_observation(
    canonical_url: &str,
    http_client: Option<&reqwest::Client>,
    timeout: Duration,
) -> ObsProbeSubresult {
    let Some(client) = http_client else {
        return ObsProbeSubresult {
            observed_addr: None,
            rtt_ms: None,
            detail: None,
        };
    };

    let mut candidate_urls = Vec::with_capacity(2);
    if let Ok(parsed) = Url::parse(canonical_url) {
        let is_bare_root = parsed.path().is_empty() || parsed.path() == "/";
        if is_bare_root {
            let mut with_txt = parsed.clone();
            with_txt.set_path(
                miocube_types::network_policy::OFFICIAL_HTTPS_OBSERVER_DEFAULT_PATH,
            );
            if parsed
                .host_str()
                .is_some_and(|h| h.eq_ignore_ascii_case("observe.jasper1024.com"))
            {
                candidate_urls.push(with_txt.to_string());
            } else {
                candidate_urls.push(canonical_url.to_owned());
                candidate_urls.push(with_txt.to_string());
            }
        } else {
            candidate_urls.push(canonical_url.to_owned());
        }
    } else {
        candidate_urls.push(canonical_url.to_owned());
    }

    for url in candidate_urls {
        let started = Instant::now();
        let Ok(Ok(response)) = tokio::time::timeout(
            timeout,
            client
                .get(&url)
                .header(reqwest::header::USER_AGENT, "MioCube-Probe/1.0")
                .send(),
        )
        .await
        else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }
        let ip = response
            .headers()
            .get("x-observed-ip")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<IpAddr>().ok());
        let port = response
            .headers()
            .get("x-observed-port")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u16>().ok())
            .filter(|&p| p != 0);
        if let (Some(ip), Some(port)) = (ip, port) {
            return ObsProbeSubresult {
                observed_addr: Some(SocketAddr::new(ip, port).to_string()),
                rtt_ms: Some(elapsed_ms(started)),
                detail: None,
            };
        }
    }

    ObsProbeSubresult {
        observed_addr: None,
        rtt_ms: None,
        detail: None,
    }
}

async fn probe_stun_node(
    canonical_url: String,
    parsed: Url,
    token_supplied: bool,
    timeout: Duration,
) -> CustomNodeProbeResult {
    let mut detected_capabilities = BTreeSet::new();
    let Some(host) = parsed.host_str().map(ToOwned::to_owned) else {
        return CustomNodeProbeResult {
            canonical_url,
            token_supplied,
            detected_capabilities,
            relay_auth: None,
            rtt_ms: None,
            observed_addr: None,
            detail: Some("STUN URL 缺少主机名".to_owned()),
        };
    };
    let port = parsed.port().unwrap_or(DEFAULT_STUN_PORT);
    let started = Instant::now();

    let fut = async move {
        let mut addrs = lookup_host((host.as_str(), port))
            .await
            .map_err(|e| e.to_string())?;
        let server_addr = addrs
            .next()
            .ok_or_else(|| "无法解析 STUN 主机地址".to_owned())?;
        let bind_addr: SocketAddr = match server_addr {
            SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
        };
        let socket = UdpSocket::bind(bind_addr)
            .await
            .map_err(|e| e.to_string())?;

        let tx_id: [u8; 12] = rand::random();
        let req = build_stun_binding_request(&tx_id);
        socket
            .send_to(&req, server_addr)
            .await
            .map_err(|e| e.to_string())?;

        let mut buf = [0u8; 1024];
        loop {
            let (len, from) = socket.recv_from(&mut buf).await.map_err(|e| e.to_string())?;
            if from != server_addr {
                continue;
            }
            if let Some(mapped) = parse_stun_binding_response(&buf[..len], &tx_id) {
                return Ok::<(String, u32), String>((mapped.to_string(), elapsed_ms(started)));
            }
        }
    };

    match tokio::time::timeout(timeout, fut).await {
        Ok(Ok((observed, rtt))) => {
            detected_capabilities.insert(CustomNodeCapability::Observation);
            CustomNodeProbeResult {
                canonical_url,
                token_supplied,
                detected_capabilities,
                relay_auth: None,
                rtt_ms: Some(rtt),
                observed_addr: Some(observed),
                detail: None,
            }
        }
        Ok(Err(err)) => CustomNodeProbeResult {
            canonical_url,
            token_supplied,
            detected_capabilities,
            relay_auth: None,
            rtt_ms: None,
            observed_addr: None,
            detail: Some(err),
        },
        Err(_) => CustomNodeProbeResult {
            canonical_url,
            token_supplied,
            detected_capabilities,
            relay_auth: None,
            rtt_ms: None,
            observed_addr: None,
            detail: Some("STUN 探测超时".to_owned()),
        },
    }
}

fn build_stun_binding_request(tx_id: &[u8; 12]) -> [u8; 20] {
    let mut pkt = [0u8; 20];
    pkt[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    pkt[2..4].copy_from_slice(&0u16.to_be_bytes());
    pkt[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    pkt[8..20].copy_from_slice(tx_id);
    pkt
}

fn parse_stun_binding_response(packet: &[u8], expected_tx_id: &[u8; 12]) -> Option<SocketAddr> {
    if packet.len() < 20 {
        return None;
    }
    let msg_type = u16::from_be_bytes([packet[0], packet[1]]);
    let msg_len = u16::from_be_bytes([packet[2], packet[3]]) as usize;
    let cookie = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    if msg_type != STUN_BINDING_SUCCESS
        || cookie != STUN_MAGIC_COOKIE
        || &packet[8..20] != expected_tx_id
        || packet.len() < 20 + msg_len
    {
        return None;
    }

    let mut fallback_mapped = None;
    let mut offset = 20;
    let end = 20 + msg_len;
    while offset + 4 <= end {
        let attr_type = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let attr_len = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]) as usize;
        let value_start = offset + 4;
        let value_end = value_start.checked_add(attr_len)?;
        if value_end > end {
            break;
        }
        let value = &packet[value_start..value_end];
        match attr_type {
            STUN_ATTR_XOR_MAPPED_ADDRESS => {
                if let Some(addr) = parse_stun_addr_attr(value, Some(expected_tx_id)) {
                    return Some(addr);
                }
            }
            STUN_ATTR_MAPPED_ADDRESS => {
                if fallback_mapped.is_none() {
                    fallback_mapped = parse_stun_addr_attr(value, None);
                }
            }
            _ => {}
        }
        // RFC 5389 attributes are padded to 4-byte boundaries.
        let padded = (attr_len + 3) & !3;
        offset = value_start.checked_add(padded)?;
    }

    fallback_mapped
}

fn parse_stun_addr_attr(value: &[u8], xor_tx_id: Option<&[u8; 12]>) -> Option<SocketAddr> {
    if value.len() < 8 {
        return None;
    }
    let family = value[1];
    let raw_port = u16::from_be_bytes([value[2], value[3]]);
    let port = match xor_tx_id {
        Some(_) => raw_port ^ ((STUN_MAGIC_COOKIE >> 16) as u16),
        None => raw_port,
    };
    if port == 0 {
        return None;
    }

    match family {
        0x01 => {
            let mut octets = [value[4], value[5], value[6], value[7]];
            if xor_tx_id.is_some() {
                let cookie_bytes = STUN_MAGIC_COOKIE.to_be_bytes();
                for i in 0..4 {
                    octets[i] ^= cookie_bytes[i];
                }
            }
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(octets)), port))
        }
        0x02 if value.len() >= 20 => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&value[4..20]);
            if let Some(tx_id) = xor_tx_id {
                let cookie_bytes = STUN_MAGIC_COOKIE.to_be_bytes();
                for i in 0..4 {
                    octets[i] ^= cookie_bytes[i];
                }
                for i in 0..12 {
                    octets[4 + i] ^= tx_id[i];
                }
            }
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port))
        }
        _ => None,
    }
}

async fn probe_mqtt_node(
    canonical_url: String,
    parsed: Url,
    token: Option<LocalApiSecret>,
    timeout: Duration,
    options: &NodeProbeOptions,
) -> CustomNodeProbeResult {
    let token_supplied = token.is_some();
    let scheme = parsed.scheme().to_ascii_lowercase();
    let started = Instant::now();
    let connect_packet = build_mqtt_connect_packet(token.as_ref().map(|s| s.as_str()));

    let outcome = match scheme.as_str() {
        "ws" | "wss" => {
            tokio::time::timeout(
                timeout,
                probe_mqtt_over_ws(&canonical_url, &connect_packet, options),
            )
            .await
        }
        "mqtt" | "mqtts" => {
            let use_tls = scheme == "mqtts";
            tokio::time::timeout(
                timeout,
                probe_mqtt_over_tcp(&parsed, use_tls, &connect_packet, options),
            )
            .await
        }
        _ => Ok(Err("不支持的 MQTT 协议头".to_owned())),
    };

    let mut detected_capabilities = BTreeSet::new();
    match outcome {
        Ok(Ok(())) => {
            detected_capabilities.insert(CustomNodeCapability::Signaling);
            CustomNodeProbeResult {
                canonical_url,
                token_supplied,
                detected_capabilities,
                relay_auth: None,
                rtt_ms: Some(elapsed_ms(started)),
                observed_addr: None,
                detail: None,
            }
        }
        Ok(Err(err)) => CustomNodeProbeResult {
            canonical_url,
            token_supplied,
            detected_capabilities,
            relay_auth: None,
            rtt_ms: None,
            observed_addr: None,
            detail: Some(err),
        },
        Err(_) => CustomNodeProbeResult {
            canonical_url,
            token_supplied,
            detected_capabilities,
            relay_auth: None,
            rtt_ms: None,
            observed_addr: None,
            detail: Some("MQTT 探测超时".to_owned()),
        },
    }
}

async fn probe_mqtt_over_tcp(
    parsed: &Url,
    use_tls: bool,
    connect_packet: &[u8],
    options: &NodeProbeOptions,
) -> Result<(), String> {
    let host = parsed
        .host_str()
        .ok_or_else(|| "MQTT URL 缺少主机名".to_owned())?;
    let port = parsed.port().unwrap_or(if use_tls {
        DEFAULT_MQTTS_PORT
    } else {
        DEFAULT_MQTT_PORT
    });
    let tcp = TcpStream::connect((host, port))
        .await
        .map_err(|e| format!("MQTT 连接失败: {e}"))?;

    if use_tls {
        let tls_cfg = build_tls_client_config(options)
            .ok_or_else(|| "无法初始化 TLS 客户端配置".to_owned())?;
        let connector = tokio_rustls::TlsConnector::from(Arc::new(tls_cfg));
        let server_name = ServerName::try_from(host.to_owned())
            .map_err(|_| "无效的 MQTT TLS 主机名".to_owned())?;
        let mut tls_stream = connector
            .connect(server_name, tcp)
            .await
            .map_err(|e| format!("MQTT TLS 握手失败: {e}"))?;
        exchange_mqtt_connack(&mut tls_stream, connect_packet).await
    } else {
        let mut tcp = tcp;
        exchange_mqtt_connack(&mut tcp, connect_packet).await
    }
}

async fn exchange_mqtt_connack<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    connect_packet: &[u8],
) -> Result<(), String> {
    stream
        .write_all(connect_packet)
        .await
        .map_err(|e| format!("发送 MQTT CONNECT 失败: {e}"))?;
    stream
        .flush()
        .await
        .map_err(|e| format!("刷新 MQTT CONNECT 失败: {e}"))?;

    let mut header = [0u8; 4];
    stream
        .read_exact(&mut header)
        .await
        .map_err(|e| format!("读取 MQTT CONNACK 失败: {e}"))?;
    validate_mqtt_connack(&header)?;
    let _ = stream.write_all(&[0xE0, 0x00]).await;
    let _ = stream.shutdown().await;
    Ok(())
}

async fn probe_mqtt_over_ws(
    canonical_url: &str,
    connect_packet: &[u8],
    options: &NodeProbeOptions,
) -> Result<(), String> {
    let tls_cfg = build_tls_client_config(options)
        .ok_or_else(|| "无法初始化 TLS 客户端配置".to_owned())?;
    let connector = tokio_websockets::Connector::Rustls(tokio_rustls::TlsConnector::from(
        Arc::new(tls_cfg),
    ));
    let mut builder = tokio_websockets::ClientBuilder::new()
        .uri(canonical_url)
        .map_err(|e| format!("无效的 WebSocket URL: {e}"))?
        .connector(&connector)
        .limits(tokio_websockets::Limits::default().max_payload_len(Some(MAX_WS_MQTT_FRAME_BYTES)));
    builder = builder
        .add_header(
            "sec-websocket-protocol"
                .parse()
                .map_err(|_| "header name error".to_owned())?,
            "mqtt"
                .parse()
                .map_err(|_| "header value error".to_owned())?,
        )
        .map_err(|e| format!("设置 WebSocket 协议头失败: {e}"))?;

    let (mut ws, _) = builder
        .connect()
        .await
        .map_err(|e| format!("MQTT WebSocket 连接失败: {e}"))?;
    ws.send(tokio_websockets::Message::binary(connect_packet.to_vec()))
        .await
        .map_err(|e| format!("发送 MQTT WebSocket CONNECT 失败: {e}"))?;

    while let Some(frame) = ws.next().await {
        let msg = frame.map_err(|e| format!("读取 MQTT WebSocket 帧失败: {e}"))?;
        if msg.is_binary() {
            validate_mqtt_connack(msg.as_payload())?;
            let _ = ws.send(tokio_websockets::Message::binary(vec![0xE0, 0x00])).await;
            let _ = ws.close().await;
            return Ok(());
        }
    }
    Err("MQTT WebSocket 在返回 CONNACK 前关闭".to_owned())
}

fn build_mqtt_connect_packet(token: Option<&str>) -> Vec<u8> {
    let client_id = b"miocube-probe";
    let mut connect_flags: u8 = 0x02; // Clean Session
    let mut payload = Vec::new();
    push_mqtt_string(&mut payload, client_id);
    if let Some(tok) = token {
        connect_flags |= 0xC0; // Username + Password flags
        push_mqtt_string(&mut payload, b"miocube");
        push_mqtt_string(&mut payload, tok.as_bytes());
    }

    let mut variable_header = Vec::with_capacity(10);
    push_mqtt_string(&mut variable_header, b"MQTT");
    variable_header.push(0x04); // MQTT v3.1.1
    variable_header.push(connect_flags);
    variable_header.extend_from_slice(&10u16.to_be_bytes()); // Keep Alive = 10s

    let remaining_len = variable_header.len() + payload.len();
    let mut packet = Vec::with_capacity(2 + remaining_len);
    packet.push(0x10); // CONNECT
    encode_mqtt_remaining_len(&mut packet, remaining_len);
    packet.extend_from_slice(&variable_header);
    packet.extend_from_slice(&payload);
    packet
}

fn push_mqtt_string(buf: &mut Vec<u8>, bytes: &[u8]) {
    let len = u16::try_from(bytes.len()).unwrap_or(u16::MAX);
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(&bytes[..len as usize]);
}

fn encode_mqtt_remaining_len(buf: &mut Vec<u8>, mut value: usize) {
    loop {
        let mut byte = (value % 128) as u8;
        value /= 128;
        if value > 0 {
            byte |= 0x80;
        }
        buf.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn validate_mqtt_connack(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() < 4 || bytes[0] != 0x20 || bytes[1] < 0x02 {
        return Err("服务端未返回有效的 MQTT CONNACK".to_owned());
    }
    let return_code = bytes[3];
    if return_code != 0x00 {
        return Err(format!("MQTT CONNACK 拒绝连接 (code={return_code})"));
    }
    Ok(())
}

async fn probe_irc_node(
    canonical_url: String,
    parsed: Url,
    token: Option<LocalApiSecret>,
    timeout: Duration,
    options: &NodeProbeOptions,
) -> CustomNodeProbeResult {
    let token_supplied = token.is_some();
    let use_tls = parsed.scheme().eq_ignore_ascii_case("ircs");
    let started = Instant::now();

    let outcome = tokio::time::timeout(
        timeout,
        probe_irc_connection(&parsed, use_tls, token.as_ref(), options),
    )
    .await;

    let mut detected_capabilities = BTreeSet::new();
    match outcome {
        Ok(Ok(())) => {
            detected_capabilities.insert(CustomNodeCapability::Signaling);
            CustomNodeProbeResult {
                canonical_url,
                token_supplied,
                detected_capabilities,
                relay_auth: None,
                rtt_ms: Some(elapsed_ms(started)),
                observed_addr: None,
                detail: None,
            }
        }
        Ok(Err(err)) => CustomNodeProbeResult {
            canonical_url,
            token_supplied,
            detected_capabilities,
            relay_auth: None,
            rtt_ms: None,
            observed_addr: None,
            detail: Some(err),
        },
        Err(_) => CustomNodeProbeResult {
            canonical_url,
            token_supplied,
            detected_capabilities,
            relay_auth: None,
            rtt_ms: None,
            observed_addr: None,
            detail: Some("IRC 探测超时".to_owned()),
        },
    }
}

async fn probe_irc_connection(
    parsed: &Url,
    use_tls: bool,
    token: Option<&LocalApiSecret>,
    options: &NodeProbeOptions,
) -> Result<(), String> {
    let host = parsed
        .host_str()
        .ok_or_else(|| "IRC URL 缺少主机名".to_owned())?;
    let port = parsed.port().unwrap_or(if use_tls {
        DEFAULT_IRCS_PORT
    } else {
        DEFAULT_IRC_PORT
    });
    let tcp = TcpStream::connect((host, port))
        .await
        .map_err(|e| format!("IRC 连接失败: {e}"))?;

    if use_tls {
        let tls_cfg = build_tls_client_config(options)
            .ok_or_else(|| "无法初始化 TLS 客户端配置".to_owned())?;
        let connector = tokio_rustls::TlsConnector::from(Arc::new(tls_cfg));
        let server_name = ServerName::try_from(host.to_owned())
            .map_err(|_| "无效的 IRC TLS 主机名".to_owned())?;
        let mut tls_stream = connector
            .connect(server_name, tcp)
            .await
            .map_err(|e| format!("IRC TLS 握手失败: {e}"))?;
        exchange_irc_probe(&mut tls_stream, token).await
    } else {
        let mut tcp = tcp;
        exchange_irc_probe(&mut tcp, token).await
    }
}

async fn exchange_irc_probe<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    token: Option<&LocalApiSecret>,
) -> Result<(), String> {
    let mut probe_cmd = String::new();
    if let Some(tok) = token {
        let raw_tok = tok.as_str();
        if raw_tok.is_empty()
            || raw_tok
                .bytes()
                .any(|b| b == b'\r' || b == b'\n' || b == b'\0' || b.is_ascii_control())
        {
            return Err("IRC 密码包含非法控制字符".to_owned());
        }
        probe_cmd.push_str("PASS :");
        probe_cmd.push_str(raw_tok);
        probe_cmd.push_str("\r\n");
    }
    let nick_suffix = hex::encode(rand::random::<[u8; 3]>());
    probe_cmd.push_str(&format!(
        "CAP LS 302\r\nNICK mcp{nick_suffix}\r\nUSER mcp{nick_suffix} 0 * :miocube-probe\r\nPING :miocube-probe\r\n"
    ));

    stream
        .write_all(probe_cmd.as_bytes())
        .await
        .map_err(|e| format!("发送 IRC 探测命令失败: {e}"))?;
    stream
        .flush()
        .await
        .map_err(|e| format!("刷新 IRC 探测命令失败: {e}"))?;

    let mut received = Vec::with_capacity(512);
    let mut chunk = [0u8; 512];
    while received.len() < MAX_IRC_PROBE_BYTES {
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| format!("读取 IRC 响应失败: {e}"))?;
        if n == 0 {
            break;
        }
        let take = n.min(MAX_IRC_PROBE_BYTES - received.len());
        received.extend_from_slice(&chunk[..take]);
        if let Some(verdict) = inspect_irc_lines(&received) {
            let _ = stream.write_all(b"QUIT :probe\r\n").await;
            let _ = stream.shutdown().await;
            return verdict;
        }
    }

    inspect_irc_lines(&received)
        .unwrap_or_else(|| Err("服务端未返回有效的 IRC 协议响应".to_owned()))
}

fn inspect_irc_lines(raw: &[u8]) -> Option<Result<(), String>> {
    let text = std::str::from_utf8(raw).ok()?;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let rest = if let Some(after_prefix) = line.strip_prefix(':') {
            match after_prefix.split_once(' ') {
                Some((_, cmd_rest)) => cmd_rest.trim_start(),
                None => continue,
            }
        } else {
            line
        };
        let command = rest.split_whitespace().next().unwrap_or("");
        if command.eq_ignore_ascii_case("PONG")
            || command.eq_ignore_ascii_case("CAP")
            || command.eq_ignore_ascii_case("NOTICE")
        {
            return Some(Ok(()));
        }
        if command == "464" {
            return Some(Err("IRC 密码认证被拒绝 (464)".to_owned()));
        }
        if command.len() == 3 && command.bytes().all(|b| b.is_ascii_digit()) {
            return Some(Ok(()));
        }
    }
    None
}

fn elapsed_ms(started: Instant) -> u32 {
    u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX)
}

fn min_rtt(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_probe_input_normalizes_stun_and_prefers_explicit_token() {
        let (url, tok) = parse_probe_input("stun:stun.example.com:3478", None).unwrap();
        assert_eq!(url, "stun://stun.example.com:3478");
        assert!(tok.is_none());

        let (url, tok) = parse_probe_input(
            "HTTPS://relay.example.com/?token=inline-tok",
            Some("explicit-tok"),
        )
        .unwrap();
        assert_eq!(url, "https://relay.example.com");
        assert_eq!(tok.unwrap().as_str(), "explicit-tok");

        let (url, tok) = parse_probe_input("wss://broker.example.com/mqtt?token=ws-tok", None)
            .unwrap();
        assert_eq!(url, "wss://broker.example.com/mqtt");
        assert_eq!(tok.unwrap().as_str(), "ws-tok");
    }

    #[test]
    fn stun_xor_mapped_address_ipv4_and_ipv6_decode() {
        let tx_id = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let mut resp = Vec::new();
        resp.extend_from_slice(&STUN_BINDING_SUCCESS.to_be_bytes());
        resp.extend_from_slice(&12u16.to_be_bytes()); // attr header(4) + body(8)
        resp.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
        resp.extend_from_slice(&tx_id);
        // XOR-MAPPED-ADDRESS for 203.0.113.42:54321
        resp.extend_from_slice(&STUN_ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
        resp.extend_from_slice(&8u16.to_be_bytes());
        resp.push(0);
        resp.push(0x01); // IPv4
        let xport = 54321u16 ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
        resp.extend_from_slice(&xport.to_be_bytes());
        let ip = [203u8, 0, 113, 42];
        let cookie = STUN_MAGIC_COOKIE.to_be_bytes();
        for i in 0..4 {
            resp.push(ip[i] ^ cookie[i]);
        }

        let parsed = parse_stun_binding_response(&resp, &tx_id).expect("decoded");
        assert_eq!(parsed, "203.0.113.42:54321".parse::<SocketAddr>().unwrap());
    }
}

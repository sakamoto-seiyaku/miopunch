//! RFC 8489 Binding, received and sent by the endpoint's retained UDP transport.
use std::{
    collections::{HashMap, HashSet},
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use iroh_base::RelayUrl;
use iroh_relay::ObservationFamily;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{
    EndpointInner, ObservationValidity, UdpMappingSample, UdpMappingSequence, net_report,
    transports,
};
use futures_util::{FutureExt as _, StreamExt as _, stream::FuturesUnordered};
use n0_watcher::Watcher as _;

const COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];
/// Maximum number of distinct Anycast IPs resolved per observer hostname and address family.
const MAX_OBSERVATION_IPS_PER_FAMILY: usize = 2;
/// RFC 9114 §8.1 `H3_NO_ERROR` graceful shutdown application error code.
const H3_NO_ERROR: noq::VarInt = noq::VarInt::from_u32(0x0100);
/// Hard cap for a single main-socket HTTP/3 request-stream response payload.
const MAX_H3_RESPONSE_BYTES: usize = 64 * 1024;
type Transaction = [u8; 12];

/// Result of a single RFC 9114 HTTP/3 request/response exchange executed over
/// this endpoint's main UDP data socket (same local UDP port as hole punching).
#[cfg(not(wasm_browser))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MainSocketH3Response {
    /// Local UDP socket binding used to send the H3 QUIC packets.
    pub local_addr: std::net::SocketAddr,
    /// Remote observer socket address that answered the request.
    pub remote_addr: std::net::SocketAddr,
    /// Raw RFC 9114 HTTP/3 request-stream payload (HEADERS + optional DATA, capped at 64 KiB).
    pub raw_h3_stream: Vec<u8>,
}

fn prepare_main_socket_h3_tls_config(
    tls_config: Arc<rustls::ClientConfig>,
) -> rustls::ClientConfig {
    let mut tls = (*tls_config).clone();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    tls.enable_early_data = false;
    tls
}

fn build_main_socket_h3_client_config(
    tls_config: Arc<rustls::ClientConfig>,
) -> io::Result<noq::ClientConfig> {
    let tls = prepare_main_socket_h3_tls_config(tls_config);
    let quic_crypto = noq::crypto::rustls::QuicClientConfig::try_from(tls)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    let mut transport = noq::TransportConfig::default();
    transport
        .max_concurrent_uni_streams(8u32.into())
        .max_concurrent_bidi_streams(4u32.into())
        .max_idle_timeout(Some(
            noq::IdleTimeout::try_from(Duration::from_secs(5)).expect("valid idle timeout"),
        ))
        .keep_alive_interval(None)
        .max_concurrent_multipath_paths(0)
        .allow_sub_base_plpmtu(false);
    let mut client_cfg = noq::ClientConfig::new(Arc::new(quic_crypto));
    client_cfg.transport_config(Arc::new(transport));
    Ok(client_cfg)
}

/// Ensures the QUIC connection is closed with `H3_NO_ERROR` before any retained
/// client/server critical HTTP/3 unidirectional streams are dropped, preventing
/// spurious `FIN`/`RESET_STREAM`/`STOP_SENDING` (`H3_CLOSED_CRITICAL_STREAM 0x104`).
struct H3ExchangeGuard {
    conn: noq::Connection,
    client_uni_streams: Vec<noq::SendStream>,
    server_uni_streams: Vec<noq::RecvStream>,
}

impl Drop for H3ExchangeGuard {
    fn drop(&mut self) {
        self.conn.close(H3_NO_ERROR, b"observed");
    }
}

fn poll_drain_retained_uni_streams(
    cx: &mut std::task::Context<'_>,
    streams: &mut [noq::RecvStream],
    finished: &mut [bool],
) {
    let mut scratch = [0u8; 256];
    for (stream, done) in streams.iter_mut().zip(finished.iter_mut()) {
        if *done {
            continue;
        }
        for iter in 0..16 {
            match stream.poll_read(cx, &mut scratch) {
                std::task::Poll::Pending => break,
                std::task::Poll::Ready(Ok(0)) | std::task::Poll::Ready(Err(_)) => {
                    *done = true;
                    break;
                }
                std::task::Poll::Ready(Ok(_)) => {
                    if iter == 15 {
                        cx.waker().wake_by_ref();
                    }
                }
            }
        }
    }
}

async fn drain_server_uni_streams(
    conn: &noq::Connection,
    streams: &mut Vec<noq::RecvStream>,
) -> std::convert::Infallible {
    let mut finished: Vec<bool> = Vec::new();
    let mut accept_closed = false;
    loop {
        if accept_closed {
            std::future::poll_fn::<(), _>(|cx| {
                poll_drain_retained_uni_streams(cx, streams, &mut finished);
                std::task::Poll::Pending
            })
            .await;
        } else {
            let accept = conn.accept_uni();
            tokio::pin!(accept);
            let accepted = std::future::poll_fn(|cx| {
                poll_drain_retained_uni_streams(cx, streams, &mut finished);
                accept.as_mut().poll(cx)
            })
            .await;
            match accepted {
                Ok(stream) => {
                    streams.push(stream);
                    finished.push(false);
                }
                Err(_) => {
                    accept_closed = true;
                }
            }
        }
    }
}

#[derive(Debug)]
struct Pending {
    destination: SocketAddr,
    sender: mpsc::Sender<(SocketAddr, Vec<u8>)>,
}

#[derive(Debug, Default)]
pub(super) struct Transactions {
    pending: Arc<Mutex<HashMap<Transaction, Pending>>>,
    generation: [Arc<Mutex<u64>>; 2],
}

struct Registration {
    pending: Arc<Mutex<HashMap<Transaction, Pending>>>,
    transaction: Transaction,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.pending
            .lock()
            .expect("STUN transactions")
            .remove(&self.transaction);
    }
}

impl Transactions {
    pub(super) fn receive(&self, destination: SocketAddr, local: SocketAddr, bytes: &[u8]) {
        if bytes.len() < 20 || bytes.len() > 1044 || bytes[4..8] != COOKIE {
            return;
        }
        let transaction: Transaction = bytes[8..20].try_into().expect("header length");
        let pending = self.pending.lock().expect("STUN transactions");
        if let Some(entry) = pending.get(&transaction)
            && entry.destination == destination
        {
            let _ = entry.sender.try_send((local, bytes.to_vec()));
        }
    }
}

/// A validated STUN response from the endpoint's actual primary IPv4 socket.
/// This is an untrusted, short-lived address candidate, never reachability or
/// membership proof. It is separate from the endpoint's QAD observations.
#[derive(Debug, Clone)]
pub struct UdpStunObservation {
    /// Configured service origin, including its DNS name.
    pub observer: RelayUrl,
    /// Resolved request destination and validated response source.
    pub destination: SocketAddr,
    /// Actual receiving socket's destination IP and bound port.
    pub local_addr: SocketAddr,
    /// XOR-MAPPED-ADDRESS returned by the service.
    pub mapped: SocketAddr,
    /// Time at which the matching response arrived.
    pub observed_at: Instant,
    /// Candidate deadline, forty seconds after receipt.
    pub valid_until: Instant,
    validity: ObservationValidity,
    network_validity: ObservationValidity,
    closed: CancellationToken,
}

impl UdpStunObservation {
    /// Recheck before using a candidate. A new STUN request, network change or
    /// endpoint close invalidates previous copies, including after a failed query.
    pub fn is_fresh(&self) -> bool {
        Instant::now() < self.valid_until
            && self.validity.is_current()
            && self.network_validity.is_current()
            && !self.closed.is_cancelled()
    }
}

fn parse(bytes: &[u8], transaction: Transaction) -> io::Result<SocketAddr> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid STUN Binding response");
    if bytes.len() < 20
        || bytes[..2] != [1, 1]
        || bytes[4..8] != COOKIE
        || bytes[8..20] != transaction
    {
        return Err(invalid());
    }
    let length = u16::from_be_bytes(bytes[2..4].try_into().unwrap()) as usize;
    if length > 1024 || length % 4 != 0 || bytes.len() != 20 + length {
        return Err(invalid());
    }
    let mut offset = 20;
    let mut mapped = None;
    while offset < bytes.len() {
        if offset + 4 > bytes.len() {
            return Err(invalid());
        }
        let kind = u16::from_be_bytes(bytes[offset..offset + 2].try_into().unwrap());
        let size = u16::from_be_bytes(bytes[offset + 2..offset + 4].try_into().unwrap()) as usize;
        let end = offset + 4 + size;
        let padded = offset + 4 + ((size + 3) & !3);
        if padded > bytes.len() {
            return Err(invalid());
        }
        let value = &bytes[offset + 4..end];
        match kind {
            0x0020 => {
                if mapped.is_some() || size < 4 || value[0] != 0 {
                    return Err(invalid());
                }
                let port = u16::from_be_bytes(value[2..4].try_into().unwrap()) ^ 0x2112;
                let ip = match (value[1], size) {
                    (1, 8) => IpAddr::V4(Ipv4Addr::from(
                        u32::from_be_bytes(value[4..8].try_into().unwrap()) ^ 0x2112a442,
                    )),
                    (2, 20) => {
                        let mut ip = [0; 16];
                        for index in 0..16 {
                            ip[index] = value[index + 4] ^ bytes[index + 4];
                        }
                        IpAddr::V6(Ipv6Addr::from(ip))
                    }
                    _ => return Err(invalid()),
                };
                if port == 0
                    || ip.is_unspecified()
                    || ip.is_multicast()
                    || matches!(ip, IpAddr::V4(ip) if ip.is_broadcast())
                {
                    return Err(invalid());
                }
                mapped = Some(SocketAddr::from((ip, port)));
            }
            // MAPPED-ADDRESS is optional legacy information; XOR takes precedence.
            0x0001 => {}
            0x8028 => {
                if size != 4 || padded != bytes.len() {
                    return Err(invalid());
                }
                let mut crc = !0u32;
                for byte in &bytes[..offset] {
                    crc ^= u32::from(*byte);
                    for _ in 0..8 {
                        crc = (crc >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(crc & 1));
                    }
                }
                if u32::from_be_bytes(value.try_into().unwrap()) != (!crc ^ 0x5354554e) {
                    return Err(invalid());
                }
            }
            // Ignore optional attributes, reject unknown comprehension-required ones.
            kind if kind >= 0x8000 => {}
            _ => return Err(invalid()),
        }
        offset = padded;
    }
    mapped.ok_or_else(invalid)
}

impl EndpointInner {
    fn begin_udp_stun_observation(&self, family: ObservationFamily) -> ObservationValidity {
        let state = &self.sock.stun.generation[usize::from(family == ObservationFamily::Ipv6)];
        let mut generation = state.lock().expect("STUN generation");
        *generation = generation.wrapping_add(1);
        ObservationValidity {
            generation: state.clone(),
            observed_generation: *generation,
        }
    }

    pub(crate) async fn resolve_observation_addrs(
        &self,
        observer: &RelayUrl,
        family: ObservationFamily,
        default_port: u16,
    ) -> io::Result<Vec<SocketAddr>> {
        let port = observer.port().unwrap_or(default_port);
        if port == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid observer destination",
            ));
        }
        let addresses = self
            .static_config
            .relay_resource_policy
            .observation_addresses(observer);
        let explicit = match family {
            ObservationFamily::Ipv4 => addresses.ipv4.map(IpAddr::V4),
            ObservationFamily::Ipv6 => addresses.ipv6.map(IpAddr::V6),
        };
        let ips: Vec<IpAddr> = match explicit {
            Some(ip) => vec![ip],
            None => match observer.host() {
                Some(url::Host::Ipv4(ip)) if family == ObservationFamily::Ipv4 => {
                    vec![IpAddr::V4(ip)]
                }
                Some(url::Host::Ipv6(ip)) if family == ObservationFamily::Ipv6 => {
                    vec![IpAddr::V6(ip)]
                }
                // Non-special URL schemes, including stun, retain numeric
                // hosts as domains. They are already resolved addresses.
                Some(url::Host::Domain(host)) if host.parse::<IpAddr>().is_ok() => {
                    match (host.parse::<IpAddr>().expect("numeric observer"), family) {
                        (ip @ IpAddr::V4(_), ObservationFamily::Ipv4)
                        | (ip @ IpAddr::V6(_), ObservationFamily::Ipv6) => vec![ip],
                        _ => return Err(io::ErrorKind::AddrNotAvailable.into()),
                    }
                }
                Some(url::Host::Domain(host)) => {
                    let resolved = match family {
                        ObservationFamily::Ipv4 => self
                            .sock
                            .dns_resolver
                            .lookup_ipv4(host.to_owned(), Duration::from_secs(2))
                            .await
                            .map_err(io::Error::other)?
                            .map(|ip| ip.to_canonical())
                            .collect::<Vec<_>>(),
                        ObservationFamily::Ipv6 => self
                            .sock
                            .dns_resolver
                            .lookup_ipv6(host.to_owned(), Duration::from_secs(2))
                            .await
                            .map_err(io::Error::other)?
                            .map(|ip| ip.to_canonical())
                            .collect::<Vec<_>>(),
                    };
                    let mut distinct = Vec::with_capacity(MAX_OBSERVATION_IPS_PER_FAMILY);
                    for ip in resolved {
                        if ip.is_unspecified()
                            || ip.is_multicast()
                            || matches!(ip, IpAddr::V4(v4) if v4.is_broadcast())
                        {
                            continue;
                        }
                        if !distinct.contains(&ip) {
                            distinct.push(ip);
                            if distinct.len() >= MAX_OBSERVATION_IPS_PER_FAMILY {
                                break;
                            }
                        }
                    }
                    if distinct.is_empty() {
                        return Err(io::Error::other("observer has no address for family"));
                    }
                    distinct
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrNotAvailable,
                        "observer has no address for family",
                    ));
                }
            },
        };
        let mut destinations = Vec::with_capacity(ips.len());
        for ip in ips {
            if ip.is_unspecified()
                || ip.is_multicast()
                || matches!(ip, IpAddr::V4(v4) if v4.is_broadcast())
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid observer destination",
                ));
            }
            destinations.push(SocketAddr::new(ip, port));
        }
        Ok(destinations)
    }

    pub(crate) async fn resolve_observation_addr(
        &self,
        observer: &RelayUrl,
        family: ObservationFamily,
        default_port: u16,
    ) -> io::Result<SocketAddr> {
        self.resolve_observation_addrs(observer, family, default_port)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| io::Error::other("observer has no address for family"))
    }

    pub(crate) async fn observe_udp_stun_for_family(
        &self,
        observer: &RelayUrl,
        family: ObservationFamily,
    ) -> io::Result<UdpStunObservation> {
        self.observe_udp_stun_in_sequence(
            observer,
            family,
            self.begin_udp_stun_observation(family),
            &|| {},
            None,
            None,
            None,
        )
        .await
    }

    pub(crate) async fn observe_udp_stun(
        &self,
        observer: &RelayUrl,
    ) -> io::Result<UdpStunObservation> {
        let family = if matches!(observer.host(), Some(url::Host::Ipv6(_)))
            || !self.sock.ip_bind_addrs.iter().any(SocketAddr::is_ipv4)
        {
            ObservationFamily::Ipv6
        } else {
            ObservationFamily::Ipv4
        };
        self.observe_udp_stun_for_family(observer, family).await
    }

    pub(crate) async fn observe_udp_mapping_round_for_family(
        &self,
        qad: &iroh_relay::RelayMap,
        stun: &[RelayUrl],
        family: ObservationFamily,
        on_work: &(impl Fn() + Sync),
        reserved: Option<(SocketAddr, ObservationValidity, transports::QadSubmission)>,
        observation_limit: usize,
        deadline: tokio::time::Instant,
    ) -> io::Result<UdpMappingSequence> {
        if !self.sock.ip_local_addrs().any(|addr| family.matches(addr)) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no binding for requested observation family",
            ));
        }
        let allowed = |url: &RelayUrl| {
            self.static_config
                .relay_resource_policy
                .allows(url, crate::endpoint::RelayResourceUse::Observation)
        };
        let relays: Vec<_> = qad
            .relays::<Vec<_>>()
            .into_iter()
            .filter(|r| allowed(&r.url))
            .collect();
        let stun: Vec<_> = stun.iter().filter(|url| allowed(url)).collect();
        if relays.is_empty() && stun.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no available mapping observers",
            ));
        }
        // A member reservation has already selected its source. Public rounds select
        // theirs against a permitted destination using the same socket routing rules.
        let (configured, network_validity, submission) = if let Some(reserved) = reserved {
            reserved
        } else {
            let observers: Vec<_> = stun
                .iter()
                .map(|url| ((*url).clone(), 3478))
                .chain(relays.iter().map(|relay| {
                    let port = relay.quic.as_ref().map_or(7842, |quic| quic.port);
                    (relay.url.clone(), port)
                }))
                .collect();
            let (binding, destination) =
                crate::endpoint::member_fusion::physical::observer_binding(
                    self, family, observers, None, deadline,
                )
                .await?;
            let validity = self.binding_route_generation(binding, destination)?;
            (binding, validity, transports::QadSubmission::new(|| {}))
        };
        let source = Some(configured.ip());
        let binding = self
            .sock
            .udp_probe_sender
            .lock()
            .await
            .ip_binding_for(source, configured)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "no sender for observation binding",
                )
            })?;
        let qad_binding = submission.on_socket(binding, source);
        let validity = self.udp_observation_generation();
        let closed = self.sock.shutdown.at_close_start.child_token();
        let round_validity = self.begin_udp_stun_observation(family);
        let check = || -> io::Result<()> {
            if closed.is_cancelled()
                || !network_validity.is_current()
                || !round_validity.is_current()
            {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "mapping observation invalidated",
                ));
            }
            if relays.iter().any(|r| !allowed(&r.url)) || stun.iter().any(|url| !allowed(url)) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "mapping observation permission changed",
                ));
            }
            Ok(())
        };
        check()?;
        let destinations = net_report::ObservationDestinations::new(observation_limit);
        let mut qad_probes = Vec::new();
        for relay in &relays {
            let has_explicit_dial = relay.quic.as_ref().is_some_and(|quic| match family {
                ObservationFamily::Ipv4 => quic.dial_addresses.ipv4.is_some(),
                ObservationFamily::Ipv6 => quic.dial_addresses.ipv6.is_some(),
            });
            let is_domain = !has_explicit_dial
                && matches!(relay.url.host(), Some(url::Host::Domain(host)) if host.parse::<IpAddr>().is_err());
            if !is_domain {
                let probe = net_report::observe_mapping_sample(
                    relay.clone(),
                    self.qad_client.clone(),
                    self.sock.dns_resolver.clone(),
                    closed.child_token(),
                    Some(&qad_binding),
                    family,
                    Some(&destinations),
                );
                qad_probes.push(
                    async move {
                        let sample = probe.await?;
                        Ok((
                            UdpMappingSample {
                                observer: sample.observer,
                                destination: sample.destination,
                                mapped: sample.mapped,
                                observed_at: sample.observed_at,
                            },
                            None,
                        ))
                    }
                    .boxed(),
                );
                continue;
            }
            let resolved_cell: Arc<
                tokio::sync::OnceCell<
                    Result<Vec<(Arc<iroh_relay::RelayConfig>, SocketAddr)>, (io::ErrorKind, String)>,
                >,
            > = Arc::new(tokio::sync::OnceCell::new());
            for slot in 0..MAX_OBSERVATION_IPS_PER_FAMILY {
                let relay = relay.clone();
                let client = self.qad_client.clone();
                let dns = self.sock.dns_resolver.clone();
                let cancel = closed.child_token();
                let qad_binding_ref = &qad_binding;
                let destinations_ref = &destinations;
                let resolved_cell = resolved_cell.clone();
                qad_probes.push(
                    async move {
                        let (pinned_relay, destination) = {
                            let resolved = resolved_cell
                                .get_or_init(|| async {
                                    net_report::resolve_mapping_observers(relay, &dns, family)
                                        .await
                                        .map_err(|err| (err.kind(), err.to_string()))
                                })
                                .await;
                            let targets = match resolved {
                                Ok(targets) => targets,
                                Err((kind, msg)) => {
                                    return Err(io::Error::new(*kind, msg.clone()));
                                }
                            };
                            let Some((pinned_relay, destination)) = targets.get(slot).cloned()
                            else {
                                return Err(io::ErrorKind::AddrNotAvailable.into());
                            };
                            (pinned_relay, destination)
                        };
                        let sample = net_report::observe_mapping_sample_resolved(
                            pinned_relay,
                            destination,
                            client,
                            dns,
                            cancel,
                            Some(qad_binding_ref),
                            family,
                            Some(destinations_ref),
                        )
                        .await?;
                        Ok((
                            UdpMappingSample {
                                observer: sample.observer,
                                destination: sample.destination,
                                mapped: sample.mapped,
                                observed_at: sample.observed_at,
                            },
                            None,
                        ))
                    }
                    .boxed(),
                );
            }
        }
        let mut stun_probes = Vec::new();
        for observer in &stun {
            let explicit = self
                .static_config
                .relay_resource_policy
                .observation_addresses(observer);
            let has_explicit = match family {
                ObservationFamily::Ipv4 => explicit.ipv4.is_some(),
                ObservationFamily::Ipv6 => explicit.ipv6.is_some(),
            };
            let is_domain = !has_explicit
                && matches!(observer.host(), Some(url::Host::Domain(host)) if host.parse::<IpAddr>().is_err());
            let slots = if is_domain {
                MAX_OBSERVATION_IPS_PER_FAMILY
            } else {
                1
            };
            let resolved_cell: Arc<
                tokio::sync::OnceCell<Result<Vec<SocketAddr>, (io::ErrorKind, String)>>,
            > = Arc::new(tokio::sync::OnceCell::new());
            for slot in 0..slots {
                let observer = *observer;
                let round_validity = round_validity.clone();
                let destinations_ref = &destinations;
                let resolved_cell = resolved_cell.clone();
                stun_probes.push(
                    async move {
                        let resolved_dest = if is_domain {
                            let resolved = resolved_cell
                                .get_or_init(|| async {
                                    self.resolve_observation_addrs(observer, family, 3478)
                                        .await
                                        .map_err(|err| (err.kind(), err.to_string()))
                                })
                                .await;
                            let destination = match resolved {
                                Ok(targets) => match targets.get(slot) {
                                    Some(&destination) => destination,
                                    None => return Err(io::ErrorKind::AddrNotAvailable.into()),
                                },
                                Err((kind, msg)) => {
                                    return Err(io::Error::new(*kind, msg.clone()));
                                }
                            };
                            Some(destination)
                        } else {
                            None
                        };
                        let sample = self
                            .observe_udp_stun_in_sequence(
                                observer,
                                family,
                                round_validity,
                                on_work,
                                Some(destinations_ref),
                                source,
                                resolved_dest,
                            )
                            .await?;
                        if sample.local_addr != configured {
                            return Err(io::Error::other("STUN received on a different UDP binding"));
                        }
                        Ok((
                            UdpMappingSample {
                                observer: sample.observer.to_string(),
                                destination: sample.destination,
                                mapped: sample.mapped,
                                observed_at: sample.observed_at.into(),
                            },
                            Some(n0_future::time::Instant::from(sample.valid_until)),
                        ))
                    }
                    .boxed(),
                );
            }
        }
        // Encrypted-first observation (decision B9): run encrypted QAD probes
        // in wave 1 and only fall back to plaintext STUN probes in wave 2 if
        // encrypted observation has not yet collected 2 distinct samples.
        let total_probe_count = qad_probes.len() + stun_probes.len();
        let waves = total_probe_count
            .min(observation_limit)
            .div_ceil(4)
            .max(1) as u32;
        let probe_budget = deadline.saturating_duration_since(tokio::time::Instant::now()) / waves;
        let mut samples: Vec<(UdpMappingSample, Option<n0_future::time::Instant>)> =
            Vec::with_capacity(2);
        let mut recheck = tokio::time::interval(Duration::from_millis(10));
        for wave_probes in [qad_probes, stun_probes] {
            if samples.len() >= 2 || wave_probes.is_empty() {
                continue;
            }
            let mut pending_probes = wave_probes.into_iter().map(|probe| async move {
                if tokio::time::Instant::now() >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                tokio::time::timeout_at(
                    deadline.min(tokio::time::Instant::now() + probe_budget),
                    probe,
                )
                .await
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        "observation station time slice expired",
                    )
                })?
            });
            let mut probes = FuturesUnordered::new();
            for probe in pending_probes.by_ref().take(4) {
                probes.push(probe);
            }
            while !probes.is_empty() {
                tokio::select! {
                    biased;
                    _ = closed.cancelled() => check()?,
                    _ = recheck.tick() => check()?,
                    result = probes.next() => {
                        check()?;
                        match result {
                            Some(Ok((sample, expiry))) if family.matches(sample.mapped)
                                && sample.mapped.port() != 0 && !sample.mapped.ip().is_unspecified()
                                && !samples.iter().any(|(s, _)| {
                                    net_report::ObservationDestKey::from_addr(s.destination)
                                        == net_report::ObservationDestKey::from_addr(sample.destination)
                                }) =>
                            {
                                samples.push((sample, expiry));
                                if samples.len() == 2 {
                                    break;
                                }
                            }
                            Some(Err(error)) if error.kind() == io::ErrorKind::PermissionDenied => return Err(error),
                            _ => {}
                        }
                        if let Some(probe) = pending_probes.next() { probes.push(probe); }
                    }
                }
            }
            drop(probes);
        }
        check()?;
        samples.sort_by_key(|(sample, _)| sample.observed_at);
        let stun_deadline = samples.iter().filter_map(|(_, expiry)| *expiry).min();
        let last = samples
            .last()
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "no current mapping observations")
            })?
            .0
            .observed_at;
        let interfaces = self.local_interfaces_watcher.clone().get();
        Ok(UdpMappingSequence {
            samples: samples.into_iter().map(|(sample, _)| sample).collect(),
            local_ips: interfaces
                .local_addresses
                .regular
                .iter()
                .chain(interfaces.local_addresses.loopback.iter())
                .copied()
                .collect(),
            valid_until: stun_deadline.unwrap_or(last + Duration::from_secs(2)),
            validity,
            network_validity,
            supersession_validity: Some(round_validity),
            traversal_deadline: stun_deadline,
            closed: Some(closed),
        })
    }

    /// One scope for the entire ordered sequence; individual queries must not
    /// invalidate earlier samples. Distinct URL names never imply distinct IPs.
    pub(crate) async fn observe_udp_stun_mapping_sequence(
        &self,
        observers: &[RelayUrl],
        on_work: &(impl Fn() + Sync),
    ) -> io::Result<UdpMappingSequence> {
        let validity = self.begin_udp_stun_observation(ObservationFamily::Ipv4);
        let network_validity = self.udp_network_generation();
        let mut destinations: HashSet<net_report::ObservationDestKey> = HashSet::new();
        let mut samples = Vec::new();
        let mut local_addr = None;
        for observer in observers {
            if !validity.is_current()
                || !network_validity.is_current()
                || self.sock.shutdown.is_closed()
            {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "STUN sequence invalidated",
                ));
            }
            if observer.scheme() != "stun"
                || observer.username() != ""
                || observer.password().is_some()
                || !self
                    .static_config
                    .relay_resource_policy
                    .allows(observer, crate::endpoint::RelayResourceUse::Observation)
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "STUN observation resource denied",
                ));
            }
            let resolved_addrs = match self
                .resolve_observation_addrs(observer, ObservationFamily::Ipv4, 3478)
                .await
            {
                Ok(addrs) => addrs,
                Err(error) => {
                    tracing::debug!(%error, "STUN UDP observation address resolution failed");
                    continue;
                }
            };
            for destination in resolved_addrs {
                if !validity.is_current()
                    || !network_validity.is_current()
                    || self.sock.shutdown.is_closed()
                {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "STUN sequence invalidated",
                    ));
                }
                match self
                    .observe_udp_stun_in_sequence(
                        observer,
                        ObservationFamily::Ipv4,
                        validity.clone(),
                        on_work,
                        None,
                        None,
                        Some(destination),
                    )
                    .await
                {
                    Ok(result) => {
                        if local_addr.is_some_and(|address| address != result.local_addr) {
                            return Err(io::Error::other("STUN sequence changed UDP socket"));
                        }
                        local_addr = Some(result.local_addr);
                        eprintln!(
                            "STUN_UDP_OBSERVED observer={} destination={} local_addr={} mapped={} current={}",
                            result.observer,
                            result.destination,
                            result.local_addr,
                            result.mapped,
                            result.is_fresh()
                        );
                        if destinations
                            .insert(net_report::ObservationDestKey::from_addr(result.destination))
                        {
                            samples.push(UdpMappingSample {
                                observer: result.observer.to_string(),
                                destination: result.destination,
                                mapped: result.mapped,
                                observed_at: result.observed_at.into(),
                            });
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                        return Err(error);
                    }
                    Err(error) => {
                        eprintln!("STUN_UDP_OBSERVATION_FAILED observer={observer} error={error}")
                    }
                }
            }
        }
        if samples.len() < 2
            || !validity.is_current()
            || !network_validity.is_current()
            || self.sock.shutdown.is_closed()
        {
            return Err(io::Error::other(
                "insufficient current distinct STUN destinations",
            ));
        }
        let interfaces = self.local_interfaces_watcher.clone().get();
        let valid_until = samples[0].observed_at + Duration::from_secs(40);
        Ok(UdpMappingSequence {
            samples,
            local_ips: interfaces
                .local_addresses
                .regular
                .iter()
                .chain(interfaces.local_addresses.loopback.iter())
                .copied()
                .collect(),
            valid_until,
            validity: validity.clone(),
            network_validity,
            supersession_validity: Some(validity),
            traversal_deadline: Some(valid_until),
            closed: Some(self.sock.shutdown.at_close_start.child_token()),
        })
    }

    async fn observe_udp_stun_in_sequence(
        &self,
        observer: &RelayUrl,
        family: ObservationFamily,
        validity: ObservationValidity,
        on_work: &(impl Fn() + Sync),
        destinations: Option<&net_report::ObservationDestinations>,
        source: Option<IpAddr>,
        resolved_destination: Option<SocketAddr>,
    ) -> io::Result<UdpStunObservation> {
        if observer.scheme() != "stun"
            || observer.username() != ""
            || observer.password().is_some()
            || !self
                .static_config
                .relay_resource_policy
                .allows(observer, crate::endpoint::RelayResourceUse::Observation)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "STUN observation resource denied",
            ));
        }
        if !self
            .sock
            .ip_bind_addrs
            .iter()
            .any(|addr| family.matches(*addr))
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "endpoint has no UDP transport for the observer family",
            ));
        }
        let closed = self.sock.shutdown.at_close_start.child_token();
        let mut sends = 0;
        let operation = async {
            let destination = match resolved_destination {
                Some(destination) => destination,
                None => {
                    self.resolve_observation_addr(observer, family, 3478)
                        .await?
                }
            };
            let binding = match source {
                Some(ip) => SocketAddr::new(ip, 0),
                None => self.udp_punching_binding_for(destination).await?,
            };
            let network_validity = self.binding_route_generation(binding, destination)?;
            let source = Some(binding.ip());
            if destinations.is_some_and(|destinations| !destinations.admit(destination)) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "duplicate or over-budget observation destination",
                ));
            }
            let transaction: Transaction = rand::random();
            let (sender, mut receiver) = mpsc::channel(8);
            {
                let mut pending = self.sock.stun.pending.lock().expect("STUN transactions");
                if pending.len() >= 8 {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "STUN query limit",
                    ));
                }
                pending.insert(
                    transaction,
                    Pending {
                        destination,
                        sender,
                    },
                );
            }
            let _registration = Registration {
                pending: self.sock.stun.pending.clone(),
                transaction,
            };
            let mut request = vec![0, 1, 0, 0];
            request.extend(COOKIE);
            request.extend(transaction);
            let mut retransmit = tokio::time::interval(Duration::from_millis(500));
            loop {
                tokio::select! {
                    _ = closed.cancelled() => return Err(io::Error::other("endpoint closed during STUN")),
                    _ = retransmit.tick(), if sends < 3 => {
                        if !network_validity.is_current() || !validity.is_current() { return Err(io::Error::other("network or observation changed during STUN")); }
                        let mut sender = self.sock.udp_probe_sender.lock().await;
                        let path = transports::FourTuple::Ip { remote: destination, local: source };
                        let packet = transports::Transmit { ecn: None, contents: &request, segment_size: None };
                        std::future::poll_fn(|cx| {
                            super::miocube_ext::check_physical_udp(destination, source)?;
                            std::pin::Pin::new(&mut *sender).poll_send(cx, &path, &packet)
                        }).await?;
                        if sends == 0 { on_work(); }
                        sends += 1;
                        eprintln!("STUN_UDP_SEND destination={destination} endpoint_binding={:?} attempt={sends} sent_to_kernel=true",
                            self.sock.ip_local_addrs().find(|addr| family.matches(*addr)));
                    },
                    packet = receiver.recv() => {
                        let (local_addr, bytes) = packet.ok_or_else(|| io::Error::other("STUN receiver stopped"))?;
                        let mapped = parse(&bytes, transaction)?;
                        if !family.matches(mapped) { return Err(io::Error::other("STUN mapping family mismatch")); }
                        let observed_at = Instant::now();
                        let result = UdpStunObservation { observer: observer.clone(), destination, local_addr, mapped,
                            observed_at, valid_until: observed_at + Duration::from_secs(40), validity: validity.clone(),
                            network_validity: network_validity.clone(), closed: closed.clone() };
                        if !result.is_fresh() { return Err(io::Error::other("STUN observation invalidated")); }
                        return Ok(result);
                    },
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(3), operation)
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("STUN Binding timed out after {sends} endpoint socket sends"),
                )
            })?
    }

    pub(crate) async fn exchange_main_socket_h3(
        &self,
        remote: SocketAddr,
        server_name: &str,
        request_frame: &[u8],
        tls_config: Arc<rustls::ClientConfig>,
        timeout: Duration,
    ) -> io::Result<MainSocketH3Response> {
        if self.sock.shutdown.is_closed() || self.sock.shutdown.is_closing() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "endpoint closed",
            ));
        }
        let remote = transports::canonical_socket_addr(remote);
        super::miocube_ext::check_physical_udp(remote, None)?;
        let family = if remote.is_ipv6() {
            ObservationFamily::Ipv6
        } else {
            ObservationFamily::Ipv4
        };
        if !self.sock.ip_local_addrs().any(|addr| family.matches(addr)) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no UDP binding for requested observation family",
            ));
        }
        let client_cfg = build_main_socket_h3_client_config(tls_config)?;
        let closed = self.sock.shutdown.at_close_start.child_token();

        let operation = async {
            let preferred_source = if !remote.ip().is_loopback() {
                match self.udp_punching_binding_for(remote).await {
                    Ok(routed) if !routed.ip().is_unspecified() && !routed.ip().is_loopback() => {
                        Some(routed.ip())
                    }
                    _ => self
                        .udp_local_candidates(family)
                        .into_iter()
                        .map(|addr| addr.ip())
                        .chain(
                            self.sock
                                .ip_local_addrs()
                                .filter(|addr| family.matches(*addr))
                                .map(|addr| addr.ip()),
                        )
                        .find(|ip| {
                            !ip.is_unspecified()
                                && !ip.is_loopback()
                                && super::miocube_ext::check_physical_udp(remote, Some(*ip)).is_ok()
                        }),
                }
            } else {
                None
            };

            let (binding, actual_source) = {
                let sender = self.sock.udp_probe_sender.lock().await;
                preferred_source
                    .and_then(|src| {
                        sender
                            .ip_binding_for(Some(src), remote)
                            .map(|binding| (binding, Some(src)))
                    })
                    .or_else(|| {
                        sender
                            .ip_binding_for(None, remote)
                            .map(|binding| (binding, None))
                    })
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::Unsupported,
                            "no UDP sender for H3 observation binding",
                        )
                    })?
            };

            let qad_binding =
                transports::QadSubmission::new(|| {}).on_socket(binding, actual_source);
            let connecting = self
                .endpoint
                .connect_with_sender_context(client_cfg, remote, server_name, &qad_binding)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
            let conn = tokio::select! {
                _ = closed.cancelled() => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotConnected,
                        "endpoint closed during H3 handshake",
                    ));
                }
                res = connecting => res.map_err(io::Error::other)?,
            };

            let mut guard = H3ExchangeGuard {
                conn,
                client_uni_streams: Vec::with_capacity(3),
                server_uni_streams: Vec::new(),
            };

            // Open the 3 RFC 9114 critical client unidirectional streams:
            // Control (0x00 + empty SETTINGS 0x04 0x00), QPACK encoder (0x02),
            // and QPACK decoder (0x03). Never call finish() and retain every
            // SendStream alive until after conn.close(...) to prevent 0x104.
            for preface in [
                &[0x00u8, 0x04, 0x00][..],
                &[0x02u8][..],
                &[0x03u8][..],
            ] {
                let mut send = guard.conn.open_uni().await.map_err(io::Error::other)?;
                send.write_all(preface).await.map_err(io::Error::other)?;
                guard.client_uni_streams.push(send);
            }

            let raw_h3_stream = {
                let conn_ref = &guard.conn;
                let server_unis = &mut guard.server_uni_streams;
                let bidi_exchange = async {
                    let (mut send, mut recv) = conn_ref.open_bi().await.map_err(io::Error::other)?;
                    send.write_all(request_frame)
                        .await
                        .map_err(io::Error::other)?;
                    send.finish().map_err(io::Error::other)?;
                    recv.read_to_end(MAX_H3_RESPONSE_BYTES)
                        .await
                        .map_err(|err| match err {
                            noq::ReadToEndError::TooLong => io::Error::new(
                                io::ErrorKind::InvalidData,
                                "H3 response stream exceeded 64 KiB limit",
                            ),
                            noq::ReadToEndError::Read(err) => io::Error::from(err),
                        })
                };
                tokio::pin!(bidi_exchange);
                tokio::select! {
                    _ = closed.cancelled() => {
                        Err(io::Error::new(
                            io::ErrorKind::NotConnected,
                            "endpoint closed during H3 exchange",
                        ))
                    }
                    result = &mut bidi_exchange => result,
                    never = drain_server_uni_streams(conn_ref, server_unis) => match never {},
                }
            };

            guard.conn.close(H3_NO_ERROR, b"observed");
            drop(guard);

            let raw_h3_stream = raw_h3_stream?;
            Ok(MainSocketH3Response {
                local_addr: binding,
                remote_addr: remote,
                raw_h3_stream,
            })
        };

        tokio::time::timeout(timeout, operation)
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "main-socket H3 exchange timed out",
                )
            })?
    }
}

#[cfg(all(test, with_crypto_provider))]
mod tests {
    use super::*;

    #[test]
    fn build_main_socket_h3_client_config_enforces_h3_alpn_and_disables_early_data() {
        let mut tls = iroh_relay::tls::CaTlsConfig::embedded()
            .client_config(iroh_relay::tls::default_provider())
            .expect("client tls config");
        tls.alpn_protocols = vec![b"http/1.1".to_vec(), b"h2".to_vec()];
        tls.enable_early_data = true;
        let tls = Arc::new(tls);

        let normalized = prepare_main_socket_h3_tls_config(tls.clone());
        assert_eq!(normalized.alpn_protocols, vec![b"h3".to_vec()]);
        assert!(!normalized.enable_early_data);

        build_main_socket_h3_client_config(tls).expect("H3 QUIC client config must build");
    }

    #[tokio::test]
    async fn exchange_main_socket_h3_roundtrip_preserves_critical_streams_and_main_port() {
        let (certs, mut server_tls) =
            iroh_relay::server::testing::self_signed_tls_certs_and_config();
        server_tls.alpn_protocols = vec![b"h3".to_vec()];
        let quic_server = noq::crypto::rustls::QuicServerConfig::try_from(server_tls)
            .expect("valid mock H3 server crypto");
        let server_cfg = noq::ServerConfig::with_crypto(Arc::new(quic_server));
        let server_ep =
            noq::Endpoint::server(server_cfg, SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .expect("bind mock H3 server");
        let server_addr = server_ep.local_addr().expect("mock H3 server local addr");

        let request_frame = b"\x01\x02\x00\x00".to_vec();
        let response_frame = b"\x01\x03\x00\x00\xd9\x00\x05hello".to_vec();
        let expected_request = request_frame.clone();
        let expected_response = response_frame.clone();

        let server_task = tokio::spawn(async move {
            let incoming = server_ep.accept().await.expect("incoming H3 connection");
            let peer_addr = incoming.remote_address();
            let conn = incoming.await.expect("mock H3 handshake");

            // Send server Control uni stream `[0x00, 0x04, 0x00]` without finishing it.
            let mut server_ctrl = conn.open_uni().await.expect("open server control stream");
            server_ctrl
                .write_all(&[0x00, 0x04, 0x00])
                .await
                .expect("write server control SETTINGS");

            // Accept the 3 client critical uni streams and verify none are closed early.
            let mut client_uni_types = Vec::with_capacity(3);
            let mut retained_client_unis = Vec::with_capacity(3);
            for _ in 0..3 {
                let mut uni = conn.accept_uni().await.expect("accept client uni stream");
                let mut stream_type = [0u8; 1];
                uni.read_exact(&mut stream_type)
                    .await
                    .expect("read client uni stream type");
                client_uni_types.push(stream_type[0]);
                if stream_type[0] == 0x00 {
                    let mut settings = [0u8; 2];
                    uni.read_exact(&mut settings)
                        .await
                        .expect("read client empty SETTINGS frame");
                    assert_eq!(settings, [0x04, 0x00]);
                }
                retained_client_unis.push(uni);
            }
            client_uni_types.sort_unstable();
            assert_eq!(client_uni_types, vec![0x00, 0x02, 0x03]);

            // Handle the H3 bidi request/response exchange.
            let (mut send_bi, mut recv_bi) = conn.accept_bi().await.expect("accept H3 bidi");
            let received_req = recv_bi.read_to_end(1024).await.expect("read H3 request");
            assert_eq!(received_req, expected_request);
            send_bi
                .write_all(&expected_response)
                .await
                .expect("write H3 response");
            send_bi.finish().expect("finish H3 response");

            // Verify server_ctrl was never stopped with STOP_SENDING / 0x104 and
            // connection closed gracefully with H3_NO_ERROR (0x0100).
            match server_ctrl.stopped().await {
                Err(noq::StoppedError::ConnectionLost(
                    noq::ConnectionError::ApplicationClosed(close),
                )) => {
                    assert_eq!(
                        close.error_code, H3_NO_ERROR,
                        "expected H3_NO_ERROR close code, got {close:?}"
                    );
                }
                other => panic!(
                    "server control stream must stay open without STOP_SENDING/0x104 until H3_NO_ERROR close, got {other:?}"
                ),
            }

            for mut uni in retained_client_unis {
                let mut byte = [0u8; 1];
                let res = uni.read(&mut byte).await;
                assert!(
                    matches!(res, Err(noq::ReadError::ConnectionLost(_))),
                    "client critical uni stream must not finish before connection close, got {res:?}"
                );
            }

            drop(server_ctrl);
            server_ep.close(H3_NO_ERROR, b"done");
            peer_addr
        });

        let endpoint = crate::Endpoint::builder(crate::endpoint::presets::Minimal)
            .relay_mode(crate::RelayMode::Disabled)
            .bind()
            .await
            .expect("bind iroh endpoint");

        let mut client_tls = iroh_relay::tls::CaTlsConfig::custom_roots(certs)
            .client_config(iroh_relay::tls::default_provider())
            .expect("client tls config");
        // Verify ALPN and early-data overrides take effect on the live handshake too.
        client_tls.alpn_protocols = vec![b"not-h3".to_vec()];
        client_tls.enable_early_data = true;

        let response = endpoint
            .exchange_main_socket_h3(
                server_addr,
                "localhost",
                &request_frame,
                Arc::new(client_tls),
                Duration::from_secs(5),
            )
            .await
            .expect("exchange_main_socket_h3");

        let server_seen_peer = server_task.await.expect("mock H3 server task");
        let main_v4_port = endpoint
            .bound_sockets()
            .into_iter()
            .find(|addr| addr.is_ipv4())
            .expect("endpoint IPv4 socket")
            .port();

        assert_eq!(response.remote_addr, server_addr);
        assert_eq!(response.raw_h3_stream, response_frame);
        assert_eq!(response.local_addr.port(), main_v4_port);
        assert_eq!(
            server_seen_peer.port(),
            main_v4_port,
            "H3 packets must use the endpoint's main UDP socket port"
        );

        endpoint.close().await;
    }
}

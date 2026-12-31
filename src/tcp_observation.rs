//! A bounded unauthenticated STUN Binding transaction over a retained TCP
//! socket. RFC 8489 sections 5, 6.2.2 and 14.2; no credentials or member data
//! are disclosed. The result is an untrusted candidate, never reachability.
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

/// The caller retains this real observation socket through path validation.
#[derive(Debug)]
pub(crate) struct TcpSocketObservation {
    pub(crate) destination: SocketAddr,
    pub(crate) listener: SocketAddr,
    pub(crate) local_addr: SocketAddr,
    pub(crate) mapped: SocketAddr,
    pub(crate) observed_at: std::time::Instant,
    pub(crate) stream: TcpStream,
    pub(crate) generation: iroh::endpoint::ObservationValidity,
    pub(crate) request: tokio_util::sync::CancellationToken,
    pub(crate) _round_listener: Option<crate::tcp_transport::TcpRoundListener>,
    pub(crate) require_live_stream: bool,
}

impl TcpSocketObservation {
    pub(crate) fn is_fresh(&self) -> bool {
        self.generation.is_current()
            && !self.request.is_cancelled()
            && self.observed_at.elapsed() < std::time::Duration::from_secs(40)
            && (!self.require_live_stream
                || matches!(self.stream.try_read(&mut [0; 1]), Err(error) if error.kind() == io::ErrorKind::WouldBlock))
    }
}

/// Returns whether `observer` is an explicit HTTPS HTTP/1.1 observation URL
/// (rather than a traditional port-3478 TCP STUN or generic relay URL).
pub(crate) fn is_https_observer_url(observer: &iroh::RelayUrl) -> bool {
    if observer.scheme() != "https" || observer.port() == Some(3478) {
        return false;
    }
    let path = observer.path();
    path.starts_with("/observe")
        || observer.host_str().is_some_and(|host| {
            host.eq_ignore_ascii_case("observe.jasper1024.com")
                || host.to_ascii_lowercase().starts_with("observe.")
        })
}

/// Returns the default TCP observation port for `observer` (`443` for explicit
/// HTTPS observers, `3478` for traditional TCP STUN observers).
pub(crate) fn default_observation_port(observer: &iroh::RelayUrl) -> u16 {
    if is_https_observer_url(observer) {
        443
    } else {
        3478
    }
}

fn https_observer_target(observer: &iroh::RelayUrl) -> Option<(String, String)> {
    if !is_https_observer_url(observer) {
        return None;
    }
    let host = match observer.host()? {
        url::Host::Domain(domain) if !domain.is_empty() => domain.to_owned(),
        url::Host::Ipv4(ip) => ip.to_string(),
        url::Host::Ipv6(ip) => ip.to_string(),
        _ => return None,
    };
    let raw_path = observer.path();
    // `iroh::RelayUrl` canonicalizes paths with a trailing `/`; strip trailing slashes
    // on non-root paths so file endpoints like `/observe.txt` are preserved verbatim.
    let trimmed = raw_path.trim_end_matches('/');
    let path = if trimmed.is_empty() {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    };
    Some((host, path))
}

pub(crate) trait ObservationEndpoint: Sync {
    fn route_observation_source(
        &self,
        configured: SocketAddr,
        destination: SocketAddr,
    ) -> io::Result<SocketAddr>;
    fn binding_route_generation(
        &self,
        source: SocketAddr,
        destination: SocketAddr,
    ) -> io::Result<iroh::endpoint::ObservationValidity>;
    fn resolve_observation_addr(
        &self,
        observer: &iroh::RelayUrl,
        family: iroh::endpoint::ObservationFamily,
    ) -> impl std::future::Future<Output = io::Result<SocketAddr>> + Send;
    fn wait_network_generation_change(
        &self,
        observed: &iroh::endpoint::ObservationValidity,
    ) -> impl std::future::Future<Output = ()> + Send;
    fn is_closed(&self) -> bool;
}
macro_rules! observation_endpoint {
    ($ty:ty) => {
        impl ObservationEndpoint for $ty {
            fn route_observation_source(
                &self,
                configured: SocketAddr,
                destination: SocketAddr,
            ) -> io::Result<SocketAddr> {
                <$ty>::route_direct_binding(self, configured, destination)
            }
            fn binding_route_generation(
                &self,
                source: SocketAddr,
                destination: SocketAddr,
            ) -> io::Result<iroh::endpoint::ObservationValidity> {
                <$ty>::binding_route_generation(self, source, destination)
            }
            async fn resolve_observation_addr(
                &self,
                observer: &iroh::RelayUrl,
                family: iroh::endpoint::ObservationFamily,
            ) -> io::Result<SocketAddr> {
                <$ty>::resolve_observation_addr(
                    self,
                    observer,
                    family,
                    default_observation_port(observer),
                )
                .await
            }
            async fn wait_network_generation_change(
                &self,
                observed: &iroh::endpoint::ObservationValidity,
            ) {
                <$ty>::wait_network_generation_change(self, observed).await;
            }
            fn is_closed(&self) -> bool {
                <$ty>::is_closed(self)
            }
        }
    };
}
observation_endpoint!(iroh::Endpoint);
observation_endpoint!(iroh::endpoint::RestrictedEndpoint);
observation_endpoint!(iroh::endpoint::ControlHandle);

/// Resolve within the transaction bound and preserve the actual listener port.
pub(crate) async fn observe(
    endpoint: &(impl ObservationEndpoint + ?Sized),
    transport: &crate::tcp_transport::TcpTransport,
    observer: &iroh::RelayUrl,
) -> io::Result<TcpSocketObservation> {
    let family = if matches!(observer.host(), Some(url::Host::Ipv6(_))) {
        iroh::endpoint::ObservationFamily::Ipv6
    } else {
        iroh::endpoint::ObservationFamily::Ipv4
    };
    observe_for_family(endpoint, transport, observer, family).await
}

pub(crate) async fn observe_for_family(
    endpoint: &(impl ObservationEndpoint + ?Sized),
    transport: &crate::tcp_transport::TcpTransport,
    observer: &iroh::RelayUrl,
    family: iroh::endpoint::ObservationFamily,
) -> io::Result<TcpSocketObservation> {
    observe_with_source(endpoint, transport, observer, family, None, None, None).await
}
pub(crate) async fn observe_from(
    endpoint: &(impl ObservationEndpoint + ?Sized),
    transport: &crate::tcp_transport::TcpTransport,
    observer: &iroh::RelayUrl,
    source: SocketAddr,
) -> io::Result<TcpSocketObservation> {
    observe_with_source(
        endpoint,
        transport,
        observer,
        if source.is_ipv6() {
            iroh::endpoint::ObservationFamily::Ipv6
        } else {
            iroh::endpoint::ObservationFamily::Ipv4
        },
        None,
        None,
        Some(source),
    )
    .await
}
pub(crate) async fn observe_on_listener(
    endpoint: &(impl ObservationEndpoint + ?Sized),
    transport: &crate::tcp_transport::TcpTransport,
    observer: &iroh::RelayUrl,
    family: iroh::endpoint::ObservationFamily,
    destination: SocketAddr,
    round_listener: crate::tcp_transport::TcpRoundListener,
    source: Option<SocketAddr>,
) -> io::Result<TcpSocketObservation> {
    observe_with_source(
        endpoint,
        transport,
        observer,
        family,
        Some(destination),
        Some(round_listener),
        source,
    )
    .await
}
async fn observe_with_source(
    endpoint: &(impl ObservationEndpoint + ?Sized),
    transport: &crate::tcp_transport::TcpTransport,
    observer: &iroh::RelayUrl,
    family: iroh::endpoint::ObservationFamily,
    resolved_destination: Option<SocketAddr>,
    round_listener: Option<crate::tcp_transport::TcpRoundListener>,
    source: Option<SocketAddr>,
) -> io::Result<TcpSocketObservation> {
    use std::time::{Duration, Instant};
    let origin = crate::resources::resource_origin(observer.as_str())
        .ok_or_else(|| io::Error::other("invalid TCP STUN origin"))?;
    let origin = format!("{origin}/{family:?}");
    let request = transport.begin_observation(&origin);
    // A dropped future cannot later publish a result. Successful callers retain
    // the token/socket and explicitly recheck freshness before candidate use.
    let cancel_on_drop = request.clone().drop_guard();
    let operation = async {
        let destination = match resolved_destination {
            Some(destination) => destination,
            None => endpoint.resolve_observation_addr(observer, family).await?,
        };
        let listener = match &round_listener {
            Some(listener) => listener.local_addr(),
            None => transport.bound_socket_addr_for(destination)?,
        };
        let mut source = source.unwrap_or(listener);
        if source.ip().is_unspecified() {
            source = endpoint.route_observation_source(source, destination)?;
        }
        if iroh::address_scope::is_link_local_ipv6_route_mismatch(source.ip(), destination.ip()) {
            return Err(io::Error::new(
                io::ErrorKind::NetworkUnreachable,
                "link-local IPv6 source cannot route to non-link-local TCP STUN destination",
            ));
        }
        let generation = endpoint.binding_route_generation(source, destination)?;
        let (mapped, stream, local_addr, is_https) =
            if let Some((server_name, path)) = https_observer_target(observer) {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let (mapped, stream) = tokio::select! {
                        result = transport.observe_https_from(
                            destination,
                            &server_name,
                            &path,
                            source,
                            None,
                            Duration::from_secs(3),
                        ) => result?,
                        _ = async {
                            while generation.is_current() && !endpoint.is_closed() {
                                endpoint.wait_network_generation_change(&generation).await;
                            }
                        } => return Err(io::Error::new(io::ErrorKind::Interrupted, "TCP HTTPS observation source binding changed")),
                    };
                    let local_addr = stream.local_addr().unwrap_or(source);
                    (mapped, stream, local_addr, true)
                }
                #[cfg(target_arch = "wasm32")]
                {
                    let _ = (server_name, path);
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "TCP HTTPS observation unavailable on wasm32",
                    ));
                }
            } else {
                let (mapped, stream) = tokio::select! {
                    result = transport.observe_from(destination, source) => result?,
                    _ = async {
                        while generation.is_current() && !endpoint.is_closed() {
                            endpoint.wait_network_generation_change(&generation).await;
                        }
                    } => return Err(io::Error::new(io::ErrorKind::Interrupted, "TCP STUN source binding changed")),
                };
                let local_addr = stream.local_addr()?;
                if stream.peer_addr()? != destination {
                    return Err(io::Error::other(
                        "TCP STUN transport changed or source mismatched",
                    ));
                }
                (mapped, stream, local_addr, false)
            };
        if local_addr.ip() != source.ip()
            || local_addr.port() != listener.port()
            || endpoint.is_closed()
            || !generation.is_current()
            || request.is_cancelled()
        {
            return Err(io::Error::other(
                "TCP STUN transport changed or source mismatched",
            ));
        }
        Ok(TcpSocketObservation {
            destination,
            listener,
            local_addr,
            mapped,
            observed_at: Instant::now(),
            stream,
            generation,
            request: request.clone(),
            _round_listener: round_listener,
            require_live_stream: !is_https,
        })
    };
    let per_ip_timeout = if https_observer_target(observer).is_some() {
        Duration::from_millis(2600)
    } else {
        Duration::from_secs(3)
    };
    let result = tokio::time::timeout(per_ip_timeout, async {
        tokio::select! {
            _ = request.cancelled() => Err(io::Error::new(io::ErrorKind::Interrupted, "TCP STUN query superseded")),
            result = operation => result,
        }
    }).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TCP STUN Binding timed out"))??;
    cancel_on_drop.disarm();
    Ok(result)
}

fn is_known_comprehension_required_attr(kind: u16) -> bool {
    matches!(
        kind,
        0x0001 // MAPPED-ADDRESS
            | 0x0002 // RESPONSE-ADDRESS (RFC 3489)
            | 0x0003 // CHANGE-REQUEST (RFC 5780 / RFC 3489)
            | 0x0004 // SOURCE-ADDRESS (RFC 3489)
            | 0x0005 // CHANGED-ADDRESS (RFC 3489)
            | 0x0006 // USERNAME
            | 0x0007 // PASSWORD (RFC 3489)
            | 0x0008 // MESSAGE-INTEGRITY
            | 0x0009 // ERROR-CODE
            | 0x000a // UNKNOWN-ATTRIBUTES
            | 0x000b // REFLECTED-FROM (RFC 3489)
            | 0x0014 // REALM
            | 0x0015 // NONCE
            | 0x001c // MESSAGE-INTEGRITY-SHA256 (RFC 8489)
            | 0x001d // PASSWORD-ALGORITHM (RFC 8489)
            | 0x001e // USERHASH (RFC 8489)
            | 0x0026 // PADDING (RFC 5780)
            | 0x0027 // RESPONSE-PORT (RFC 5780)
    )
}

fn parse_binding_response(
    header: &[u8; 20],
    attributes: &[u8],
    transaction: &[u8; 12],
) -> io::Result<SocketAddr> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid STUN TCP binding response",
        )
    };
    let length = u16::from_be_bytes(header[2..4].try_into().unwrap()) as usize;
    if header[..2] != [1, 1]
        || header[4..8] != [0x21, 0x12, 0xa4, 0x42]
        || header[8..] != transaction[..]
        || length > 1024
        || length % 4 != 0
        || attributes.len() != length
    {
        return Err(invalid());
    }
    let mut offset = 0;
    let mut candidate = None;
    while offset < length {
        if offset + 4 > length {
            return Err(invalid());
        }
        let kind = u16::from_be_bytes(attributes[offset..offset + 2].try_into().unwrap());
        let size =
            u16::from_be_bytes(attributes[offset + 2..offset + 4].try_into().unwrap()) as usize;
        let end = offset + 4 + size;
        if offset + 4 + ((size + 3) & !3) > length {
            return Err(invalid());
        }
        let value = &attributes[offset + 4..end];
        if kind == 0x0020 {
            // RFC 5389 §15.2 / RFC 8489 §14.2: receivers MUST ignore the first
            // reserved byte (value[0]) of XOR-MAPPED-ADDRESS.
            if candidate.is_some() || size < 4 {
                return Err(invalid());
            }
            let port = u16::from_be_bytes(value[2..4].try_into().unwrap()) ^ 0x2112;
            let address = match (value[1], size) {
                (1, 8) => {
                    let ip = Ipv4Addr::from(
                        u32::from_be_bytes(value[4..8].try_into().unwrap()) ^ 0x2112a442,
                    );
                    if ip.is_broadcast() {
                        return Err(invalid());
                    }
                    IpAddr::V4(ip)
                }
                (2, 20) => {
                    let mut bytes = [0; 16];
                    for index in 0..16 {
                        bytes[index] = value[4 + index] ^ header[4 + index];
                    }
                    IpAddr::V6(Ipv6Addr::from(bytes))
                }
                _ => return Err(invalid()),
            };
            if port == 0 || address.is_unspecified() || address.is_multicast() {
                return Err(invalid());
            }
            candidate = Some(SocketAddr::from((address, port)));
        } else if kind < 0x8000 && !is_known_comprehension_required_attr(kind) {
            return Err(invalid());
        }
        offset += 4 + ((size + 3) & !3);
    }
    if offset != length {
        return Err(invalid());
    }
    candidate.ok_or_else(invalid)
}

pub(crate) async fn binding(mut stream: TcpStream) -> io::Result<(SocketAddr, TcpStream)> {
    let transaction: [u8; 12] = rand::random();
    let mut request = vec![0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42];
    request.extend(transaction);
    stream.write_all(&request).await?;
    let mut header = [0; 20];
    stream.read_exact(&mut header).await?;
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid STUN TCP binding response",
        )
    };
    let length = u16::from_be_bytes(header[2..4].try_into().unwrap()) as usize;
    if header[..2] != [1, 1]
        || header[4..8] != request[4..8]
        || header[8..] != transaction
        || length > 1024
        || length % 4 != 0
    {
        return Err(invalid());
    }
    let mut attributes = vec![0; length];
    stream.read_exact(&mut attributes).await?;
    let candidate = parse_binding_response(&header, &attributes, &transaction)?;
    Ok((candidate, stream))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn append_attr(buf: &mut Vec<u8>, kind: u16, value: &[u8]) {
        buf.extend_from_slice(&kind.to_be_bytes());
        buf.extend_from_slice(&(value.len() as u16).to_be_bytes());
        buf.extend_from_slice(value);
        let pad = (4 - (value.len() % 4)) % 4;
        buf.extend(std::iter::repeat_n(0u8, pad));
    }

    fn build_response(transaction: &[u8; 12], attributes: &[u8]) -> ([u8; 20], Vec<u8>) {
        let mut header = [0u8; 20];
        header[0..2].copy_from_slice(&[0x01, 0x01]);
        header[2..4].copy_from_slice(&(attributes.len() as u16).to_be_bytes());
        header[4..8].copy_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
        header[8..20].copy_from_slice(transaction);
        (header, attributes.to_vec())
    }

    fn encode_xor_mapped_v4(addr: std::net::SocketAddrV4, reserved: u8) -> Vec<u8> {
        let mut value = Vec::with_capacity(8);
        value.push(reserved);
        value.push(1);
        value.extend_from_slice(&(addr.port() ^ 0x2112).to_be_bytes());
        value.extend_from_slice(&(u32::from(*addr.ip()) ^ 0x2112a442).to_be_bytes());
        value
    }

    fn encode_xor_mapped_v6(
        addr: std::net::SocketAddrV6,
        transaction: &[u8; 12],
        reserved: u8,
    ) -> Vec<u8> {
        let mut mask = [0u8; 16];
        mask[0..4].copy_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
        mask[4..16].copy_from_slice(transaction);
        let mut value = Vec::with_capacity(20);
        value.push(reserved);
        value.push(2);
        value.extend_from_slice(&(addr.port() ^ 0x2112).to_be_bytes());
        let octets = addr.ip().octets();
        for i in 0..16 {
            value.push(octets[i] ^ mask[i]);
        }
        value
    }

    fn encode_mapped_v4(addr: std::net::SocketAddrV4) -> Vec<u8> {
        let mut value = Vec::with_capacity(8);
        value.push(0);
        value.push(1);
        value.extend_from_slice(&addr.port().to_be_bytes());
        value.extend_from_slice(&addr.ip().octets());
        value
    }

    #[test]
    fn stun_binding_ignores_known_comprehension_required_attrs_and_nonzero_reserved() {
        let tx = [0x11u8; 12];
        let v4 = std::net::SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 42), 54321);
        let mut attrs = Vec::new();
        // Coexisting legacy MAPPED-ADDRESS (0x0001) and CHANGED-ADDRESS (0x0005)
        append_attr(&mut attrs, 0x0001, &encode_mapped_v4(v4));
        append_attr(&mut attrs, 0x0005, &encode_mapped_v4(v4));
        // Non-zero reserved byte (0xab) in XOR-MAPPED-ADDRESS must be ignored per RFC 5389/8489
        append_attr(&mut attrs, 0x0020, &encode_xor_mapped_v4(v4, 0xab));
        // Comprehension-optional SOFTWARE (0x8022)
        append_attr(&mut attrs, 0x8022, b"test-stun");
        let (header, body) = build_response(&tx, &attrs);
        let parsed = parse_binding_response(&header, &body, &tx).expect("valid v4 binding");
        assert_eq!(parsed, SocketAddr::V4(v4));

        // IPv6 with non-zero reserved byte and coexisting MAPPED-ADDRESS
        let v6 =
            std::net::SocketAddrV6::new("2001:db8::99".parse::<Ipv6Addr>().unwrap(), 44321, 0, 0);
        let mut attrs_v6 = Vec::new();
        append_attr(&mut attrs_v6, 0x0001, &encode_mapped_v4(v4));
        append_attr(&mut attrs_v6, 0x0020, &encode_xor_mapped_v6(v6, &tx, 0xff));
        let (header_v6, body_v6) = build_response(&tx, &attrs_v6);
        let parsed_v6 =
            parse_binding_response(&header_v6, &body_v6, &tx).expect("valid v6 binding");
        assert_eq!(parsed_v6, SocketAddr::V6(v6));
    }

    #[test]
    fn stun_binding_rejects_unknown_comprehension_required_and_missing_xor_mapped() {
        let tx = [0x22u8; 12];
        let v4 = std::net::SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 7), 41234);

        // Truly unknown comprehension-required attribute (< 0x8000) must be rejected
        let mut unknown_attrs = Vec::new();
        append_attr(&mut unknown_attrs, 0x00ff, &[1, 2, 3, 4]);
        append_attr(&mut unknown_attrs, 0x0020, &encode_xor_mapped_v4(v4, 0));
        let (header, body) = build_response(&tx, &unknown_attrs);
        let err = parse_binding_response(&header, &body, &tx)
            .expect_err("unknown comprehension-required attribute must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Response containing only MAPPED-ADDRESS without XOR-MAPPED-ADDRESS must fail
        let mut mapped_only = Vec::new();
        append_attr(&mut mapped_only, 0x0001, &encode_mapped_v4(v4));
        let (header, body) = build_response(&tx, &mapped_only);
        let err = parse_binding_response(&header, &body, &tx)
            .expect_err("response missing XOR-MAPPED-ADDRESS must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn binding_over_tcp_accepts_mapped_address_and_nonzero_reserved_byte() {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let expected = std::net::SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 9), 51515);
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 20];
            sock.read_exact(&mut req).await.unwrap();
            let tx: [u8; 12] = req[8..20].try_into().unwrap();
            let mut attrs = Vec::new();
            append_attr(&mut attrs, 0x0001, &encode_mapped_v4(expected));
            append_attr(&mut attrs, 0x0020, &encode_xor_mapped_v4(expected, 0x55));
            let (header, body) = build_response(&tx, &attrs);
            sock.write_all(&header).await.unwrap();
            sock.write_all(&body).await.unwrap();
        });
        let client = TcpStream::connect(addr).await.unwrap();
        let (mapped, _stream) = binding(client).await.expect("STUN TCP binding succeeds");
        assert_eq!(mapped, SocketAddr::V4(expected));
        server.await.unwrap();
    }

    #[test]
    fn https_observer_url_classification_and_default_ports() {
        let stun_tcp: iroh::RelayUrl = "stun+tcp://turn.cloudflare.com:3478/".parse().unwrap();
        assert!(!is_https_observer_url(&stun_tcp));
        assert_eq!(default_observation_port(&stun_tcp), 3478);

        let generic_relay: iroh::RelayUrl = "https://relay.example.com/".parse().unwrap();
        assert!(!is_https_observer_url(&generic_relay));
        assert_eq!(default_observation_port(&generic_relay), 3478);

        let explicit_3478: iroh::RelayUrl =
            "https://observe.example.com:3478/observe.txt".parse().unwrap();
        assert!(!is_https_observer_url(&explicit_3478));
        assert_eq!(default_observation_port(&explicit_3478), 3478);

        let official_https: iroh::RelayUrl = "https://observe.jasper1024.com/".parse().unwrap();
        assert!(is_https_observer_url(&official_https));
        assert_eq!(default_observation_port(&official_https), 443);

        let custom_observe: iroh::RelayUrl =
            "https://obs.custom.example:8443/observe.txt".parse().unwrap();
        assert!(is_https_observer_url(&custom_observe));
        assert_eq!(default_observation_port(&custom_observe), 443);
        assert_eq!(
            https_observer_target(&custom_observe),
            Some(("obs.custom.example".to_owned(), "/observe.txt".to_owned()))
        );
    }
}

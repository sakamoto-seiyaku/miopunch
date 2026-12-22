use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    num::NonZeroU16,
    sync::Arc,
    time::Duration,
};

use igd_next::{
    AddAnyPortError, GatewayIpVersion, GetExternalIpError, RemovePortError, SearchError,
    aio as aigd,
};
use n0_error::{e, stack_error};
use netwatch::interfaces::is_excluded_virtual_ip;
use tracing::debug;

use super::Metrics;

pub type Gateway = aigd::Gateway<aigd::tokio::Tokio>;

use crate::{Protocol, defaults::UPNP_SEARCH_TIMEOUT as SEARCH_TIMEOUT};

/// Seconds we ask the router to maintain the port mapping. Use 2 hours for now.
const PORT_MAPPING_LEASE_DURATION_SECONDS: u32 = 2 * 60 * 60;

/// Tailscale uses the recommended port mapping lifetime for PMP, which is 2 hours. So we assume a
/// half lifetime of 1h. See <https://datatracker.ietf.org/doc/html/rfc6886#section-3.3>
const HALF_LIFETIME: Duration = Duration::from_secs(60 * 60);

/// Upper bound on an entire UPnP mapping acquisition (SSDP + GetExternalIP + AddPort).
const UPNP_MAPPING_TIMEOUT: Duration = Duration::from_secs(4);

/// Upper bound on an individual UPnP DeletePortMapping SOAP request during shutdown/reconfig.
const UPNP_RELEASE_TIMEOUT: Duration = Duration::from_millis(800);

/// Name with which we register the mapping in the router.
const PORT_MAPPING_DESCRIPTION: &str = "miocube-portmap";

#[derive(derive_more::Debug, Clone)]
pub struct Mapping {
    /// Protocol for this mapping.
    protocol: igd_next::PortMappingProtocol,
    /// The internet Gateway device (router) used to create this mapping.
    #[debug("{}", gateway)]
    gateway: Gateway,
    /// The external address obtained by this mapping.
    external_ip: Ipv4Addr,
    /// External port obtained by this mapping.
    external_port: NonZeroU16,
}

#[allow(missing_docs)]
#[stack_error(derive, add_meta, std_sources, from_sources)]
#[non_exhaustive]
pub enum Error {
    #[error("Zero external port")]
    ZeroExternalPort {},
    #[error("igd device's external ip is ipv6")]
    NotIpv4 {},
    #[error("igd device returned an invalid external ipv4 address")]
    InvalidExternalIp {},
    #[error("discovered UPnP gateway did not match the active non-virtual IPv4 router")]
    InvalidGateway {},
    #[error("UPnP operation timed out")]
    Timeout {},
    #[error("Remove Port")]
    RemovePort { source: RemovePortError },
    #[error("Search")]
    Search { source: SearchError },
    #[error("Get external IP")]
    GetExternalIp { source: GetExternalIpError },
    #[error("Add any port")]
    AddAnyPort { source: AddAnyPortError },
    #[error("IO")]
    Io { source: std::io::Error },
}

fn is_valid_external_ipv4(ip: Ipv4Addr) -> bool {
    crate::is_valid_external_ipv4(ip)
}

fn gateway_matches_expected(gateway: &Gateway, expected_gateway: Ipv4Addr) -> bool {
    let IpAddr::V4(gw_ip) = gateway.addr.ip() else {
        return false;
    };
    if is_excluded_virtual_ip(IpAddr::V4(gw_ip)) {
        return false;
    }
    #[cfg(test)]
    if expected_gateway.is_loopback() {
        return true;
    }
    gw_ip == expected_gateway
}

async fn search_gateway_on(local_ip: Ipv4Addr, expected_gateway: Ipv4Addr) -> Result<Gateway, Error> {
    let mut opts = igd_next::SearchOptions::default();
    opts.bind_addr = SocketAddr::V4(SocketAddrV4::new(local_ip, 0));
    opts.gateway_ip_version = GatewayIpVersion::V4;
    opts.timeout = Some(SEARCH_TIMEOUT);
    opts.single_search_timeout = Some(SEARCH_TIMEOUT);
    let gateway = tokio::time::timeout(SEARCH_TIMEOUT + Duration::from_millis(250), aigd::tokio::search_gateway(opts))
        .await
        .map_err(|_| e!(Error::Timeout))??;
    if !gateway_matches_expected(&gateway, expected_gateway) {
        debug!(
            discovered = %gateway.addr,
            expected = %expected_gateway,
            "ignoring UPnP gateway that does not match active default IPv4 gateway"
        );
        return Err(e!(Error::InvalidGateway));
    }
    Ok(gateway)
}

impl Mapping {
    pub(crate) async fn new(
        protocol: Protocol,
        local_addr: Ipv4Addr,
        port: NonZeroU16,
        expected_gateway: Ipv4Addr,
        gateway: Option<Gateway>,
        preferred_port: Option<NonZeroU16>,
    ) -> Result<Self, Error> {
        tokio::time::timeout(
            UPNP_MAPPING_TIMEOUT,
            Self::new_inner(protocol, local_addr, port, expected_gateway, gateway, preferred_port),
        )
        .await
        .map_err(|_| e!(Error::Timeout))?
    }

    async fn new_inner(
        protocol: Protocol,
        local_addr: Ipv4Addr,
        port: NonZeroU16,
        expected_gateway: Ipv4Addr,
        gateway: Option<Gateway>,
        preferred_port: Option<NonZeroU16>,
    ) -> Result<Self, Error> {
        let local_sock = SocketAddrV4::new(local_addr, port.into());

        // search for a gateway if there is not one already
        let gateway = if let Some(known_gateway) = gateway {
            known_gateway
        } else {
            search_gateway_on(local_addr, expected_gateway).await?
        };

        let IpAddr::V4(external_ip) = gateway.get_external_ip().await? else {
            return Err(e!(Error::NotIpv4));
        };
        if !is_valid_external_ipv4(external_ip) {
            return Err(e!(Error::InvalidExternalIp));
        }

        let protocol = match protocol {
            Protocol::Udp => igd_next::PortMappingProtocol::UDP,
            Protocol::Tcp => igd_next::PortMappingProtocol::TCP,
        };

        // if we are trying to get a specific external port, try this first. If this fails, default
        // to try to get any port
        if let Some(external_port) = preferred_port
            && gateway
                .add_port(
                    protocol,
                    external_port.into(),
                    local_sock.into(),
                    PORT_MAPPING_LEASE_DURATION_SECONDS,
                    PORT_MAPPING_DESCRIPTION,
                )
                .await
                .is_ok()
        {
            return Ok(Mapping {
                protocol,
                gateway,
                external_ip,
                external_port,
            });
        }

        let external_port = gateway
            .add_any_port(
                protocol,
                local_sock.into(),
                PORT_MAPPING_LEASE_DURATION_SECONDS,
                PORT_MAPPING_DESCRIPTION,
            )
            .await?
            .try_into()
            .map_err(|_| e!(Error::ZeroExternalPort))?;

        Ok(Mapping {
            protocol,
            gateway,
            external_ip,
            external_port,
        })
    }

    pub fn half_lifetime(&self) -> Duration {
        HALF_LIFETIME
    }

    /// Releases the mapping with a strict upper bound so dead gateways cannot stall shutdown.
    pub(crate) async fn release(self) -> Result<(), Error> {
        let Mapping {
            gateway,
            external_port,
            protocol,
            ..
        } = self;
        tokio::time::timeout(
            UPNP_RELEASE_TIMEOUT,
            gateway.remove_port(protocol, external_port.into()),
        )
        .await
        .map_err(|_| e!(Error::Timeout))??;
        Ok(())
    }

    /// Returns the external gateway ip and port that can be used to contact this node.
    pub fn external(&self) -> (Ipv4Addr, NonZeroU16) {
        (self.external_ip, self.external_port)
    }
}

/// Searches for UPnP gateways on the active non-virtual IPv4 interface.
pub async fn probe_available(
    local_ip: Ipv4Addr,
    expected_gateway: Ipv4Addr,
    metrics: &Arc<Metrics>,
) -> Option<Gateway> {
    metrics.upnp_probes.inc();

    match search_gateway_on(local_ip, expected_gateway).await {
        Ok(gateway) => Some(gateway),
        Err(e) => {
            metrics.upnp_probes_failed.inc();
            debug!("upnp probe failed: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

    #[tokio::test]
    async fn mapping_rejects_oversized_soap_response() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request).await;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\n\r\n")
                .await;
            let _ = stream.write_all(&vec![b' '; 4 * 1024 * 1024]).await;
            std::future::pending::<()>().await;
        });
        let gateway = Gateway {
            addr,
            root_url: "/rootDesc.xml".to_string(),
            control_url: "/ctl".to_string(),
            control_schema_url: "/scpd.xml".to_string(),
            control_schema: HashMap::new(),
            service_type: "urn:schemas-upnp-org:service:WANIPConnection:1".to_string(),
            provider: aigd::tokio::Tokio,
        };
        let mapping = tokio::time::timeout(
            Duration::from_secs(5),
            Mapping::new(
                Protocol::Udp,
                Ipv4Addr::LOCALHOST,
                NonZeroU16::new(9586).unwrap(),
                Ipv4Addr::LOCALHOST,
                Some(gateway),
                None,
            ),
        )
        .await;
        server.abort();
        assert!(matches!(mapping, Ok(Err(_))), "{mapping:?}");
    }

    #[test]
    fn gateway_matches_expected_and_rejects_mismatched_or_virtual() {
        let gw = |ip: Ipv4Addr| Gateway {
            addr: SocketAddr::V4(SocketAddrV4::new(ip, 5000)),
            root_url: "/rootDesc.xml".to_string(),
            control_url: "/ctl/IPConn".to_string(),
            control_schema_url: "/scpd.xml".to_string(),
            control_schema: HashMap::new(),
            service_type: "urn:schemas-upnp-org:service:WANIPConnection:1".to_string(),
            provider: aigd::tokio::Tokio,
        };
        assert!(gateway_matches_expected(
            &gw(Ipv4Addr::new(192, 168, 1, 1)),
            Ipv4Addr::new(192, 168, 1, 1)
        ));
        assert!(!gateway_matches_expected(
            &gw(Ipv4Addr::new(192, 168, 1, 254)),
            Ipv4Addr::new(192, 168, 1, 1)
        ));
        let _guard = netwatch::interfaces::register_virtual_network_exclusion(
            netwatch::interfaces::VirtualNetworkExclusionSpec {
                ipv4_cidrs: vec![(Ipv4Addr::new(100, 64, 0, 0), 10)],
                ..Default::default()
            },
        );
        assert!(!gateway_matches_expected(
            &gw(Ipv4Addr::new(100, 64, 0, 1)),
            Ipv4Addr::new(100, 64, 0, 1)
        ));
        assert!(is_valid_external_ipv4(Ipv4Addr::new(203, 0, 113, 7)));
        assert!(!is_valid_external_ipv4(Ipv4Addr::UNSPECIFIED));
        assert!(!is_valid_external_ipv4(Ipv4Addr::LOCALHOST));
        assert!(!is_valid_external_ipv4(Ipv4Addr::new(224, 0, 0, 1)));
    }

    #[tokio::test]
    async fn release_times_out_within_bounded_budget_on_unresponsive_gateway() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let blackhole = tokio::spawn(async move {
            if let Ok((_sock, _)) = listener.accept().await {
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        });
        let mapping = Mapping {
            protocol: igd_next::PortMappingProtocol::UDP,
            gateway: Gateway {
                addr,
                root_url: "/rootDesc.xml".to_string(),
                control_url: "/ctl/IPConn".to_string(),
                control_schema_url: "/scpd.xml".to_string(),
                control_schema: HashMap::from([(
                    "DeletePortMapping".to_string(),
                    vec![
                        "NewRemoteHost".to_string(),
                        "NewExternalPort".to_string(),
                        "NewProtocol".to_string(),
                    ],
                )]),
                service_type: "urn:schemas-upnp-org:service:WANIPConnection:1".to_string(),
                provider: aigd::tokio::Tokio,
            },
            external_ip: Ipv4Addr::new(203, 0, 113, 9),
            external_port: NonZeroU16::new(45000).unwrap(),
        };
        let started = std::time::Instant::now();
        let err = mapping
            .release()
            .await
            .expect_err("unresponsive gateway release must time out");
        blackhole.abort();
        assert!(matches!(err, Error::Timeout { .. }), "got {err:?}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "UPnP release exceeded bounded timeout: {:?}",
            started.elapsed()
        );
    }
}

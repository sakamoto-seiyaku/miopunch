//! Portmapper integration.
//!
//! Wraps the real [`portmapper`] crate when the `portmapper` feature is enabled,
//! or provides a no-op stub otherwise.

use std::net::SocketAddrV4;

use tokio::sync::watch;

/// Configuration for the portmapper service (UPnP, PCP, NAT-PMP).
///
/// Port mapping asks the local router to open an external port so peers can
/// reach this endpoint directly, improving connectivity behind NATs. The
/// ordinary default enables UPnP, PCP, and NAT-PMP with priority
/// `PCP -> NAT-PMP -> UPnP`. Each protocol can also be toggled independently
/// at startup or live via [`crate::Endpoint::set_portmapper_config`].
///
/// Used with [`crate::endpoint::Builder::portmapper_config`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PortmapperConfig {
    /// Enable selected automatic port mapping protocols.
    Enabled {
        /// Enable UPnP IGD.
        upnp: bool,
        /// Enable PCP (RFC 6887).
        pcp: bool,
        /// Enable NAT-PMP (RFC 6886).
        nat_pmp: bool,
    },
    /// Disable portmapping entirely (zero gateway packets).
    Disabled,
}

impl Default for PortmapperConfig {
    fn default() -> Self {
        Self::all()
    }
}

impl PortmapperConfig {
    /// Enable all three protocols (UPnP, PCP, NAT-PMP).
    pub const fn all() -> Self {
        Self::Enabled {
            upnp: true,
            pcp: true,
            nat_pmp: true,
        }
    }

    /// Build a config from individual per-protocol flags.
    /// Collapses to [`Self::Disabled`] when all three flags are `false`.
    pub const fn from_protocols(upnp: bool, pcp: bool, nat_pmp: bool) -> Self {
        if upnp || pcp || nat_pmp {
            Self::Enabled { upnp, pcp, nat_pmp }
        } else {
            Self::Disabled
        }
    }

    /// Returns `(upnp, pcp, nat_pmp)` booleans.
    pub const fn protocols(&self) -> (bool, bool, bool) {
        match *self {
            Self::Enabled { upnp, pcp, nat_pmp } => (upnp, pcp, nat_pmp),
            Self::Disabled => (false, false, false),
        }
    }

    /// Returns whether at least one mapping protocol is enabled.
    pub const fn any_enabled(&self) -> bool {
        let (u, p, n) = self.protocols();
        u || p || n
    }
}

/// Protocol that produced an active port mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PortmapperProtocol {
    /// Port Control Protocol (RFC 6887).
    Pcp,
    /// NAT Port Mapping Protocol (RFC 6886).
    NatPmp,
    /// Universal Plug and Play IGD.
    Upnp,
}

/// Availability probe results for the three port mapping protocols.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PortmapperProbe {
    /// Whether a UPnP gateway responded.
    pub upnp: bool,
    /// Whether PCP responded.
    pub pcp: bool,
    /// Whether NAT-PMP responded.
    pub nat_pmp: bool,
}

/// Read-only runtime snapshot of an endpoint's port mapping state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PortmapperStatus {
    /// Currently mapped external IPv4 address, if any.
    pub external_address: Option<SocketAddrV4>,
    /// Protocol owning `external_address`, if active.
    pub active_protocol: Option<PortmapperProtocol>,
    /// Last probe output on the current network attachment, if available.
    pub last_probe: Option<PortmapperProbe>,
}

/// Creates a portmapper client according to `config`.
///
/// When `allow_hot_reconfigure` is `true` on native builds with the `portmapper`
/// feature, an active client is created even if all protocols are initially
/// disabled so runtime `update_config` calls can enable mapping without
/// restarting the endpoint; while disabled it sends zero packets.
pub(crate) fn create_client(config: &PortmapperConfig, allow_hot_reconfigure: bool) -> Client {
    #[cfg(all(not(wasm_browser), feature = "portmapper"))]
    {
        if !allow_hot_reconfigure {
            let (tx, rx) = watch::channel(None);
            return Client::Disabled { _tx: tx, rx };
        }
        let (enable_upnp, enable_pcp, enable_nat_pmp) = config.protocols();
        Client::Enabled(::portmapper::Client::new(::portmapper::Config {
            enable_upnp,
            enable_pcp,
            enable_nat_pmp,
            protocol: ::portmapper::Protocol::Udp,
        }))
    }
    #[cfg(not(all(not(wasm_browser), feature = "portmapper")))]
    {
        let _ = (config, allow_hot_reconfigure);
        let (tx, rx) = watch::channel(None);
        Client::Disabled { _tx: tx, rx }
    }
}

/// Portmapper client: either the real implementation or a no-op.
///
/// The disabled variant is used when the `portmapper` feature is off, on wasm,
/// or when no IPv4 UDP port is bound and portmapping is disabled.
#[derive(Debug, Clone)]
pub(crate) enum Client {
    /// The real portmapper client (requires the `portmapper` feature).
    #[cfg(all(not(wasm_browser), feature = "portmapper"))]
    Enabled(::portmapper::Client),
    /// No-op: keeps the sender alive so the receiver never closes.
    Disabled {
        _tx: watch::Sender<Option<SocketAddrV4>>,
        rx: watch::Receiver<Option<SocketAddrV4>>,
    },
}

impl Client {
    pub(crate) fn procure_mapping(&self, _network_changed: bool) {
        match self {
            #[cfg(all(not(wasm_browser), feature = "portmapper"))]
            Client::Enabled(c) if _network_changed => c.network_changed(),
            #[cfg(all(not(wasm_browser), feature = "portmapper"))]
            Client::Enabled(c) => c.procure_mapping(),
            Client::Disabled { .. } => {}
        }
    }

    pub(crate) fn update_local_port(&self, _port: std::num::NonZeroU16) {
        match self {
            #[cfg(all(not(wasm_browser), feature = "portmapper"))]
            Client::Enabled(c) => c.update_local_port(_port),
            Client::Disabled { .. } => {}
        }
    }

    pub(crate) fn update_config(&self, config: &PortmapperConfig) {
        match self {
            #[cfg(all(not(wasm_browser), feature = "portmapper"))]
            Client::Enabled(c) => {
                let (upnp, pcp, nat_pmp) = config.protocols();
                c.update_config(upnp, pcp, nat_pmp);
            }
            Client::Disabled { .. } => {
                let _ = config;
            }
        }
    }

    pub(crate) async fn update_config_and_wait(&self, config: &PortmapperConfig) {
        match self {
            #[cfg(all(not(wasm_browser), feature = "portmapper"))]
            Client::Enabled(c) => {
                let (upnp, pcp, nat_pmp) = config.protocols();
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(1),
                    c.update_config_and_wait(upnp, pcp, nat_pmp),
                )
                .await;
            }
            Client::Disabled { .. } => {
                let _ = config;
            }
        }
    }

    pub(crate) fn status(&self) -> PortmapperStatus {
        match self {
            #[cfg(all(not(wasm_browser), feature = "portmapper"))]
            Client::Enabled(c) => {
                let st = c.watch_status().borrow().clone();
                PortmapperStatus {
                    external_address: st.external_address,
                    active_protocol: st.active_protocol.map(|p| match p {
                        ::portmapper::MappingProtocol::Pcp => PortmapperProtocol::Pcp,
                        ::portmapper::MappingProtocol::NatPmp => PortmapperProtocol::NatPmp,
                        ::portmapper::MappingProtocol::Upnp => PortmapperProtocol::Upnp,
                    }),
                    last_probe: st.last_probe.map(|p| PortmapperProbe {
                        upnp: p.upnp,
                        pcp: p.pcp,
                        nat_pmp: p.nat_pmp,
                    }),
                }
            }
            Client::Disabled { .. } => PortmapperStatus::default(),
        }
    }

    pub(crate) fn deactivate(&self) {
        match self {
            #[cfg(all(not(wasm_browser), feature = "portmapper"))]
            Client::Enabled(c) => c.deactivate(),
            Client::Disabled { .. } => {}
        }
    }

    /// Bounded caller shutdown awaits the mapping service's own release attempt.
    pub(crate) async fn deactivate_and_wait(&self) {
        match self {
            #[cfg(all(not(wasm_browser), feature = "portmapper"))]
            Client::Enabled(c) => c.deactivate_and_wait().await,
            Client::Disabled { .. } => {}
        }
    }

    pub(crate) fn watch_external_address(&self) -> watch::Receiver<Option<SocketAddrV4>> {
        match self {
            #[cfg(all(not(wasm_browser), feature = "portmapper"))]
            Client::Enabled(c) => c.watch_external_address(),
            Client::Disabled { rx, .. } => rx.clone(),
        }
    }
}

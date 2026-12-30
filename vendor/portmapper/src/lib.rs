//! Port mapping client and service.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddrV4},
    num::NonZeroU16,
    sync::Arc,
    time::{Duration, Instant},
};

use current_mapping::CurrentMapping;
use n0_error::{e, stack_error};
use n0_future::StreamExt;
use netwatch::interfaces::{HomeRouter, is_excluded_virtual_ip};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::task::AbortOnDropHandle;
use tracing::{Instrument, debug, info_span, trace};

mod current_mapping;
mod mapping;
mod metrics;
mod nat_pmp;
mod pcp;
mod upnp;
mod util;
mod defaults {
    use std::time::Duration;

    /// Maximum duration a UPnP search can take before timing out.
    pub(crate) const UPNP_SEARCH_TIMEOUT: Duration = Duration::from_secs(1);

    /// Timeout to receive a response from a PCP server.
    pub(crate) const PCP_RECV_TIMEOUT: Duration = Duration::from_millis(500);

    /// Timeout to receive a response from a NAT-PMP server.
    pub(crate) const NAT_PMP_RECV_TIMEOUT: Duration = Duration::from_millis(500);
}

pub use mapping::MappingProtocol;
pub use metrics::Metrics;

/// Read-only snapshot of the port mapping service state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MappingStatus {
    /// Currently active mapped external address, if any.
    pub external_address: Option<SocketAddrV4>,
    /// Protocol that produced `external_address`, if active.
    pub active_protocol: Option<MappingProtocol>,
    /// Most recent protocol availability probe result on the current attachment.
    pub last_probe: Option<ProbeOutput>,
}

/// If a port mapping service has been seen within the last [`AVAILABILITY_TRUST_DURATION`] it will
/// not be probed again.
const AVAILABILITY_TRUST_DURATION: Duration = Duration::from_secs(60 * 10); // 10 minutes

/// Capacity of the channel to communicate with the long-running service.
const SERVICE_CHANNEL_CAPACITY: usize = 32; // should be plenty

/// If a port mapping service has not been seen within the last [`UNAVAILABILITY_TRUST_DURATION`]
/// we allow trying a mapping using said protocol.
const UNAVAILABILITY_TRUST_DURATION: Duration = Duration::from_secs(60 * 5); // 5 minutes

/// Output of a port mapping probe.
#[derive(Debug, Clone, PartialEq, Eq, derive_more::Display)]
#[display("portmap={{ UPnP: {upnp}, PMP: {nat_pmp}, PCP: {pcp} }}")]
pub struct ProbeOutput {
    /// If UPnP can be considered available.
    pub upnp: bool,
    /// If PCP can be considered available.
    pub pcp: bool,
    /// If PMP can be considered available.
    pub nat_pmp: bool,
}

impl ProbeOutput {
    /// Indicates if all port mapping protocols are available.
    pub fn all_available(&self) -> bool {
        self.upnp && self.pcp && self.nat_pmp
    }
}

#[allow(missing_docs)]
#[stack_error(derive, add_meta)]
#[derive(Clone)]
#[non_exhaustive]
pub enum ProbeError {
    #[error("Mapping channel is full")]
    ChannelFull,
    #[error("Mapping channel is closed")]
    ChannelClosed,
    #[error("No gateway found for probe")]
    NoGateway,
    #[error("gateway found is ipv6, ignoring")]
    Ipv6Gateway,
    #[error("Probe task stopped. is_panic: {is_panic}, is_cancelled: {is_cancelled}")]
    Join { is_panic: bool, is_cancelled: bool },
}

#[derive(derive_more::Debug)]
enum Message {
    /// Attempt to get a mapping if the local port is set but there is no mapping.
    ProcureMapping,
    NetworkChanged,
    /// Acknowledge after cancelling creation and attempting release of our mapping.
    Deactivate {
        completed: oneshot::Sender<()>,
    },
    /// Request to update the local port.
    ///
    /// The resulting external address can be obtained subscribing using
    /// [`Client::watch_external_address`].
    /// A value of `None` will deactivate port mapping.
    UpdateLocalPort {
        local_port: Option<NonZeroU16>,
    },
    /// Request to probe the port mapping protocols.
    ///
    /// The requester should wait for the result at the [`oneshot::Receiver`] counterpart of the
    /// [`oneshot::Sender`].
    Probe {
        /// Sender side to communicate the result of the probe.
        #[debug("_")]
        result_tx: oneshot::Sender<Result<ProbeOutput, ProbeError>>,
    },
    /// Live update of enabled mapping protocols without tearing down the service.
    UpdateConfig {
        enable_upnp: bool,
        enable_pcp: bool,
        enable_nat_pmp: bool,
        #[debug("_")]
        completed: Option<oneshot::Sender<()>>,
    },
}

/// Configuration for UDP or TCP network protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    /// UDP protocol.
    Udp,
    /// TCP protocol.
    Tcp,
}

/// Configures which port mapping protocols are enabled in the [`Service`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Whether UPnP is enabled.
    pub enable_upnp: bool,
    /// Whether PCP is enabled.
    pub enable_pcp: bool,
    /// Whether PMP is enabled.
    pub enable_nat_pmp: bool,
    /// Whether to use UDP or TCP.
    pub protocol: Protocol,
}

impl Config {
    /// Returns whether at least one mapping protocol is enabled.
    pub fn any_enabled(&self) -> bool {
        self.enable_upnp || self.enable_pcp || self.enable_nat_pmp
    }

    /// Returns whether the given protocol is enabled by this configuration.
    pub fn allows(&self, proto: MappingProtocol) -> bool {
        match proto {
            MappingProtocol::Pcp => self.enable_pcp,
            MappingProtocol::NatPmp => self.enable_nat_pmp,
            MappingProtocol::Upnp => self.enable_upnp,
        }
    }

    /// Enabled protocols ordered strictly by preference: PCP -> NAT-PMP -> UPnP.
    pub(crate) fn enabled_protocols(&self) -> Vec<MappingProtocol> {
        let mut list = Vec::with_capacity(3);
        if self.enable_pcp {
            list.push(MappingProtocol::Pcp);
        }
        if self.enable_nat_pmp {
            list.push(MappingProtocol::NatPmp);
        }
        if self.enable_upnp {
            list.push(MappingProtocol::Upnp);
        }
        list
    }
}

impl Default for Config {
    /// By default all port mapping protocols are enabled for UDP.
    fn default() -> Self {
        Config {
            enable_upnp: true,
            enable_pcp: true,
            enable_nat_pmp: true,
            protocol: Protocol::Udp,
        }
    }
}

/// Port mapping client.
#[derive(Debug, Clone)]
pub struct Client {
    /// A watcher over the most recent external address obtained from port mapping.
    ///
    /// See [`watch::Receiver`].
    port_mapping: watch::Receiver<Option<SocketAddrV4>>,
    /// A watcher over the read-only mapping & probe status snapshot.
    status: watch::Receiver<MappingStatus>,
    /// Channel used to communicate with the port mapping service.
    service_tx: mpsc::Sender<Message>,
    /// Metrics collected by the service.
    metrics: Arc<Metrics>,
    /// A handle to the service that will cancel the spawned task once the client is dropped.
    _service_handle: std::sync::Arc<AbortOnDropHandle<()>>,
}

impl Default for Client {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl Client {
    /// Create a new port mapping client.
    pub fn new(config: Config) -> Self {
        Self::with_metrics(config, Default::default())
    }

    /// Create a new port mapping client with an initial probe jitter to stagger
    /// concurrent UDP/TCP gateway discovery on low-end home routers.
    pub fn new_with_probe_jitter(config: Config, probe_jitter: Duration) -> Self {
        Self::with_metrics_and_jitter(config, Default::default(), probe_jitter)
    }

    /// Creates a new port mapping client with a previously created metrics collector.
    pub fn with_metrics(config: Config, metrics: Arc<Metrics>) -> Self {
        Self::with_metrics_and_jitter(config, metrics, Duration::ZERO)
    }

    fn with_metrics_and_jitter(
        config: Config,
        metrics: Arc<Metrics>,
        probe_jitter: Duration,
    ) -> Self {
        let (service_tx, service_rx) = mpsc::channel(SERVICE_CHANNEL_CAPACITY);

        let (service, watcher, status) =
            Service::new(config, service_rx, metrics.clone(), probe_jitter);

        let handle = AbortOnDropHandle::new(tokio::spawn(
            async move { service.run().await }.instrument(info_span!("portmapper.service")),
        ));

        Client {
            port_mapping: watcher,
            status,
            service_tx,
            metrics,
            _service_handle: std::sync::Arc::new(handle),
        }
    }

    /// Request a probe to the port mapping protocols.
    ///
    /// Returns the [`oneshot::Receiver`] used to obtain the result of the probe.
    pub fn probe(&self) -> oneshot::Receiver<Result<ProbeOutput, ProbeError>> {
        let (result_tx, result_rx) = oneshot::channel();

        if let Err(e) = self.service_tx.try_send(Message::Probe { result_tx }) {
            use mpsc::error::TrySendError::*;

            // recover the sender and return the error there
            let (result_tx, e) = match e {
                Full(Message::Probe { result_tx }) => (result_tx, e!(ProbeError::ChannelFull)),
                Closed(Message::Probe { result_tx }) => (result_tx, e!(ProbeError::ChannelClosed)),
                Full(_) | Closed(_) => unreachable!("Sent value is a probe."),
            };

            // sender was just created. If it's dropped we have two send error and are likely
            // shutting down
            // NOTE: second Err is infallible match due to being the sent value
            if let Err(Err(e)) = result_tx.send(Err(e)) {
                trace!("Failed to request probe: {e}")
            }
        }
        result_rx
    }

    /// Try to get a mapping for the last local port if there isn't one already.
    pub fn procure_mapping(&self) {
        // requester can't really do anything with this error if returned, so we log it
        if let Err(e) = self.service_tx.try_send(Message::ProcureMapping) {
            trace!("Failed to request mapping {e}")
        }
    }

    /// Invalidate failure history after a route or gateway generation change.
    pub fn network_changed(&self) {
        if let Err(error) = self.service_tx.try_send(Message::NetworkChanged) {
            trace!("Failed to notify port mapper of network change {error}");
        }
    }

    /// Update the local port.
    ///
    /// If the port changes, this will trigger a port mapping attempt.
    pub fn update_local_port(&self, local_port: NonZeroU16) {
        let local_port = Some(local_port);
        // requester can't really do anything with this error if returned, so we log it
        if let Err(e) = self
            .service_tx
            .try_send(Message::UpdateLocalPort { local_port })
        {
            trace!("Failed to update local port {e}")
        }
    }

    /// Deactivate port mapping.
    pub fn deactivate(&self) {
        // requester can't really do anything with this error if returned, so we log it
        if let Err(e) = self
            .service_tx
            .try_send(Message::UpdateLocalPort { local_port: None })
        {
            trace!("Failed to deactivate port mapping {e}")
        }
    }

    /// Deactivate and wait for the service to attempt release of its own mapping.
    /// Gateway failures are logged; callers can bound this operation at shutdown.
    pub async fn deactivate_and_wait(&self) {
        let (completed, receiver) = oneshot::channel();
        if self
            .service_tx
            .send(Message::Deactivate { completed })
            .await
            .is_ok()
        {
            let _ = receiver.await;
        }
    }

    /// Watch the external address for changes in the mappings.
    pub fn watch_external_address(&self) -> watch::Receiver<Option<SocketAddrV4>> {
        self.port_mapping.clone()
    }

    /// Watch the read-only port mapping status snapshot (active protocol, external address, last probe).
    pub fn watch_status(&self) -> watch::Receiver<MappingStatus> {
        self.status.clone()
    }

    /// Live-update the enabled protocols without restarting the service.
    ///
    /// Disabled active mappings are released immediately; newly enabled protocols
    /// start mapping immediately if a local port is bound.
    pub fn update_config(&self, enable_upnp: bool, enable_pcp: bool, enable_nat_pmp: bool) {
        if let Err(e) = self.service_tx.try_send(Message::UpdateConfig {
            enable_upnp,
            enable_pcp,
            enable_nat_pmp,
            completed: None,
        }) {
            trace!("Failed to update port mapping config {e}");
        }
    }

    /// Live-update the enabled protocols and wait until the service has applied the change
    /// (including releasing any now-disabled active mapping).
    pub async fn update_config_and_wait(
        &self,
        enable_upnp: bool,
        enable_pcp: bool,
        enable_nat_pmp: bool,
    ) {
        let (completed, receiver) = oneshot::channel();
        if self
            .service_tx
            .send(Message::UpdateConfig {
                enable_upnp,
                enable_pcp,
                enable_nat_pmp,
                completed: Some(completed),
            })
            .await
            .is_ok()
        {
            let _ = receiver.await;
        }
    }

    /// Returns the metrics collected by the service.
    pub fn metrics(&self) -> &Arc<Metrics> {
        &self.metrics
    }
}

/// Port mapping protocol information obtained during a probe.
#[derive(Debug)]
struct Probe {
    /// Attachment `(local_ip, gateway)` for which this probe was recorded.
    attachment: Option<(Ipv4Addr, Ipv4Addr)>,
    /// When was the probe last updated.
    last_probe: Instant,
    /// Which protocols were probed on `attachment` at `last_probe`.
    probed_upnp: bool,
    probed_pcp: bool,
    probed_nat_pmp: bool,
    /// The last [`upnp::Gateway`] and when was it last seen.
    last_upnp_gateway_addr: Option<(upnp::Gateway, Instant)>,
    /// Last time PCP was seen.
    last_pcp: Option<Instant>,
    /// Last time NAT-PMP was seen.
    last_nat_pmp: Option<Instant>,
}

impl Probe {
    /// An empty probe set to `now`.
    fn empty() -> Self {
        Self {
            attachment: None,
            last_probe: Instant::now(),
            probed_upnp: false,
            probed_pcp: false,
            probed_nat_pmp: false,
            last_upnp_gateway_addr: None,
            last_pcp: None,
            last_nat_pmp: None,
        }
    }

    /// An expired empty probe that will trigger discovery on first attempt.
    fn expired() -> Self {
        let mut probe = Self::empty();
        if let Some(in_the_past) = probe.last_probe.checked_sub(AVAILABILITY_TRUST_DURATION) {
            probe.last_probe = in_the_past;
        }
        probe
    }

    /// Create a new probe based on a previous output.
    async fn from_output(
        config: Config,
        output: ProbeOutput,
        local_ip: Ipv4Addr,
        gateway: Ipv4Addr,
        metrics: Arc<Metrics>,
    ) -> Probe {
        let ProbeOutput { upnp, pcp, nat_pmp } = output;
        let Config {
            enable_upnp,
            enable_pcp,
            enable_nat_pmp,
            protocol: _,
        } = config;
        let run_upnp = enable_upnp && !upnp;
        let run_pcp = enable_pcp && !pcp;
        let run_nat_pmp = enable_nat_pmp && !nat_pmp;

        let mut upnp_probing_task = util::MaybeFuture {
            inner: run_upnp.then(|| {
                let metrics = metrics.clone();
                Box::pin(async move {
                    upnp::probe_available(local_ip, gateway, &metrics)
                        .await
                        .map(|addr| (addr, Instant::now()))
                })
            }),
        };

        let mut pcp_probing_task = util::MaybeFuture {
            inner: run_pcp.then(|| {
                let metrics = metrics.clone();
                Box::pin(async move {
                    metrics.pcp_probes.inc();
                    pcp::probe_available(local_ip, gateway)
                        .await
                        .then(Instant::now)
                })
            }),
        };

        let mut nat_pmp_probing_task = util::MaybeFuture {
            inner: run_nat_pmp.then(|| {
                Box::pin(async {
                    nat_pmp::probe_available(local_ip, gateway)
                        .await
                        .then(Instant::now)
                })
            }),
        };

        let mut upnp_done = upnp_probing_task.inner.is_none();
        let mut pcp_done = pcp_probing_task.inner.is_none();
        let mut nat_pmp_done = nat_pmp_probing_task.inner.is_none();

        let mut probe = Probe::empty();
        probe.attachment = Some((local_ip, gateway));
        probe.probed_upnp = run_upnp || (enable_upnp && upnp);
        probe.probed_pcp = run_pcp || (enable_pcp && pcp);
        probe.probed_nat_pmp = run_nat_pmp || (enable_nat_pmp && nat_pmp);

        while !upnp_done || !pcp_done || !nat_pmp_done {
            tokio::select! {
                last_upnp_gateway_addr = &mut upnp_probing_task, if !upnp_done => {
                    trace!("tick: upnp probe ready");
                    probe.last_upnp_gateway_addr = last_upnp_gateway_addr;
                    upnp_done = true;
                },
                last_nat_pmp = &mut nat_pmp_probing_task, if !nat_pmp_done => {
                    trace!("tick: nat_pmp probe ready");
                    probe.last_nat_pmp = last_nat_pmp;
                    nat_pmp_done = true;
                },
                last_pcp = &mut pcp_probing_task, if !pcp_done => {
                    trace!("tick: pcp probe ready");
                    probe.last_pcp = last_pcp;
                    pcp_done = true;
                },
            }
        }

        probe.last_probe = Instant::now();
        probe
    }

    /// Returns a [`ProbeOutput`] indicating which services can be considered available.
    fn output(&self) -> ProbeOutput {
        let now = Instant::now();

        // check if the last UPnP gateway is valid
        let upnp = self
            .last_upnp_gateway_addr
            .as_ref()
            .map(|(_gateway_addr, last_probed)| *last_probed + AVAILABILITY_TRUST_DURATION > now)
            .unwrap_or_default();

        let pcp = self
            .last_pcp
            .as_ref()
            .map(|last_probed| *last_probed + AVAILABILITY_TRUST_DURATION > now)
            .unwrap_or_default();

        let nat_pmp = self
            .last_nat_pmp
            .as_ref()
            .map(|last_probed| *last_probed + AVAILABILITY_TRUST_DURATION > now)
            .unwrap_or_default();

        ProbeOutput { upnp, pcp, nat_pmp }
    }

    fn output_for_config(&self, config: &Config) -> ProbeOutput {
        let out = self.output();
        ProbeOutput {
            upnp: config.enable_upnp && out.upnp,
            pcp: config.enable_pcp && out.pcp,
            nat_pmp: config.enable_nat_pmp && out.nat_pmp,
        }
    }

    fn clear_disabled(&mut self, config: &Config) {
        if !config.enable_upnp {
            self.last_upnp_gateway_addr = None;
            self.probed_upnp = false;
        }
        if !config.enable_pcp {
            self.last_pcp = None;
            self.probed_pcp = false;
        }
        if !config.enable_nat_pmp {
            self.last_nat_pmp = None;
            self.probed_nat_pmp = false;
        }
    }

    fn has_fresh_probe_for(&self, attachment: (Ipv4Addr, Ipv4Addr), config: &Config) -> bool {
        if self.attachment != Some(attachment) {
            return false;
        }
        let now = Instant::now();
        if self.last_probe + AVAILABILITY_TRUST_DURATION <= now {
            return false;
        }
        let output = self.output_for_config(config);
        let any_available = output.upnp || output.pcp || output.nat_pmp;
        if !any_available && self.last_probe + UNAVAILABILITY_TRUST_DURATION <= now {
            return false;
        }
        (!config.enable_upnp || self.probed_upnp)
            && (!config.enable_pcp || self.probed_pcp)
            && (!config.enable_nat_pmp || self.probed_nat_pmp)
    }

    /// Updates a probe with the `Some` values of another probe that is _assumed_ newer.
    fn update(&mut self, probe: Probe, metrics: &Arc<Metrics>) {
        let Probe {
            attachment,
            last_probe,
            probed_upnp,
            probed_pcp,
            probed_nat_pmp,
            last_upnp_gateway_addr,
            last_pcp,
            last_nat_pmp,
        } = probe;
        if attachment.is_some() && self.attachment != attachment {
            self.last_upnp_gateway_addr = None;
            self.last_pcp = None;
            self.last_nat_pmp = None;
            self.probed_upnp = false;
            self.probed_pcp = false;
            self.probed_nat_pmp = false;
            self.attachment = attachment;
        }
        if probed_upnp {
            self.probed_upnp = true;
        }
        if probed_pcp {
            self.probed_pcp = true;
        }
        if probed_nat_pmp {
            self.probed_nat_pmp = true;
        }
        if last_upnp_gateway_addr.is_some() {
            metrics.upnp_available.inc();
            let new_gateway = last_upnp_gateway_addr
                .as_ref()
                .map(|(addr, _last_seen)| addr);
            let old_gateway = self
                .last_upnp_gateway_addr
                .as_ref()
                .map(|(addr, _last_seen)| addr);
            if new_gateway != old_gateway {
                metrics.upnp_gateway_updated.inc();
                debug!(
                    "upnp gateway changed {:?} -> {:?}",
                    old_gateway
                        .map(|gw| gw.to_string())
                        .unwrap_or("None".into()),
                    new_gateway
                        .map(|gw| gw.to_string())
                        .unwrap_or("None".into())
                )
            };
            self.last_upnp_gateway_addr = last_upnp_gateway_addr;
        }
        if last_pcp.is_some() {
            metrics.pcp_available.inc();
            self.last_pcp = last_pcp;
        }
        if last_nat_pmp.is_some() {
            self.last_nat_pmp = last_nat_pmp;
        }

        self.last_probe = last_probe;
    }
}

// mainly to make clippy happy
type ProbeResult = Result<ProbeOutput, ProbeError>;

/// Result of one background mapping attempt, optionally carrying a freshly collected probe.
#[derive(Debug)]
struct MappingAttemptOutcome {
    epoch: u64,
    result: Result<mapping::Mapping, mapping::Error>,
    probe: Option<Probe>,
    clear_upnp_gateway: bool,
}

/// Snapshot passed into a background mapping attempt so it never touches `Service` state directly.
struct ProbeSnapshot {
    needs_probe: bool,
    output: ProbeOutput,
    known_upnp_gateway: Option<upnp::Gateway>,
}

/// A port mapping client.
#[derive(Debug)]
pub struct Service {
    retry: MappingRetry,
    gateway_task: Option<AbortOnDropHandle<GatewaySnapshot>>,
    config: Config,
    probe_jitter: Duration,
    /// Local port to map.
    local_port: Option<NonZeroU16>,
    /// Channel over which the service is informed of messages.
    ///
    /// The service will stop when all senders are gone.
    rx: mpsc::Receiver<Message>,
    /// Currently active mapping.
    current_mapping: CurrentMapping,
    /// Read-only status publisher.
    status_tx: watch::Sender<MappingStatus>,
    /// Last updated probe.
    full_probe: Probe,
    /// Monotonic generation bumped on `NetworkChanged` so stale in-flight attempts are discarded.
    network_epoch: u64,
    /// Task attempting to get a port mapping.
    ///
    /// This task will be cancelled if a request to set the local port or config arrives before it's
    /// finished.
    mapping_task: Option<AbortOnDropHandle<MappingAttemptOutcome>>,
    /// Task probing the necessary protocols.
    ///
    /// Requests for a probe that arrive while this task is still in progress will receive the same
    /// result.
    probing_task: Option<(AbortOnDropHandle<Probe>, Vec<oneshot::Sender<ProbeResult>>)>,
    metrics: Arc<Metrics>,
    #[cfg(test)]
    gateway_override: Option<Result<(Ipv4Addr, Ipv4Addr), ProbeError>>,
}

type GatewaySnapshot = (
    Result<(Ipv4Addr, Ipv4Addr), ProbeError>,
    Option<(Ipv4Addr, NonZeroU16)>,
);

#[derive(Debug, Default)]
struct MappingRetry {
    attachment: Option<(Ipv4Addr, Ipv4Addr)>,
    failures: u32,
    after: Option<Instant>,
}

impl MappingRetry {
    fn failed(&mut self, now: Instant) {
        // First retry fits one normal refresh, sustained failures saturate
        // between two and four minutes. Never sleep in the service loop.
        let upper = Duration::from_secs(15 << self.failures.min(4));
        self.failures = self.failures.saturating_add(1);
        self.after = Some(now + upper / 2 + upper.mul_f64(rand::random::<f64>() * 0.5));
    }

    fn cooling(&self, now: Instant) -> bool {
        self.after.is_some_and(|after| now < after)
    }
}

impl Service {
    fn new(
        config: Config,
        rx: mpsc::Receiver<Message>,
        metrics: Arc<Metrics>,
        probe_jitter: Duration,
    ) -> (
        Self,
        watch::Receiver<Option<SocketAddrV4>>,
        watch::Receiver<MappingStatus>,
    ) {
        let (current_mapping, watcher) = CurrentMapping::new(metrics.clone());
        let (status_tx, status_rx) = watch::channel(MappingStatus::default());
        let service = Service {
            retry: MappingRetry::default(),
            gateway_task: None,
            config,
            probe_jitter,
            local_port: None,
            rx,
            current_mapping,
            status_tx,
            full_probe: Probe::expired(),
            network_epoch: 0,
            mapping_task: None,
            probing_task: None,
            metrics,
            #[cfg(test)]
            gateway_override: None,
        };

        (service, watcher, status_rx)
    }

    fn publish_status(&self) {
        let external_address = self
            .current_mapping
            .external()
            .map(|(ip, port)| SocketAddrV4::new(ip, port.into()));
        let active_protocol = self.current_mapping.active_protocol();
        let last_probe = self
            .full_probe
            .attachment
            .map(|_| self.full_probe.output_for_config(&self.config));
        let next = MappingStatus {
            external_address,
            active_protocol,
            last_probe,
        };
        self.status_tx.send_if_modified(|current| {
            if *current != next {
                *current = next;
                true
            } else {
                false
            }
        });
    }

    /// Cancels any in-flight mapping task and releases a mapping that won the finish race.
    async fn cancel_mapping_task(&mut self) -> bool {
        let Some(task) = self.mapping_task.take() else {
            return false;
        };
        let running = !task.is_finished();
        if running {
            task.abort();
        }
        if let Ok(MappingAttemptOutcome {
            result: Ok(mapping),
            ..
        }) = task.await
            && let Err(error) = mapping.release().await
        {
            debug!("failed to release completed pending mapping: {error}");
        }
        running
    }

    fn cancel_probing_task(&mut self) {
        if let Some((task, receivers)) = self.probing_task.take() {
            task.abort();
            for tx in receivers {
                let _ = tx.send(Err(e!(ProbeError::Join {
                    is_panic: false,
                    is_cancelled: true,
                })));
            }
        }
    }

    /// Clears the current mapping and cancels any in-flight mapping task, releasing both concurrently
    /// so worst-case UPnP teardown fits within one bounded release window.
    async fn cancel_and_invalidate_mapping(&mut self) {
        let pending = self.mapping_task.take();
        let old = self.current_mapping.update(None);
        self.publish_status();
        let pending_release = async {
            let Some(task) = pending else {
                return;
            };
            if !task.is_finished() {
                task.abort();
            }
            if let Ok(MappingAttemptOutcome {
                result: Ok(mapping),
                ..
            }) = task.await
                && let Err(error) = mapping.release().await
            {
                debug!("failed to release completed pending mapping: {error}");
            }
        };
        let old_release = async {
            if let Some(old_mapping) = old
                && let Err(e) = old_mapping.release().await
            {
                debug!("failed to release mapping {e}");
            }
        };
        tokio::join!(pending_release, old_release);
    }

    /// Clears the current mapping and releases it.
    async fn invalidate_mapping(&mut self) {
        let old = self.current_mapping.update(None);
        self.publish_status();
        if let Some(old_mapping) = old
            && let Err(e) = old_mapping.release().await
        {
            debug!("failed to release mapping {e}");
        }
    }

    async fn run(mut self) {
        debug!("portmap starting");
        loop {
            tokio::select! {
                msg = self.rx.recv() => {
                    trace!("tick: msg {msg:?}");
                    match msg {
                        Some(msg) => {
                            self.handle_msg(msg).await;
                        },
                        None => {
                            debug!("portmap service channel dropped. Likely shutting down.");
                            break;
                        }
                    }
                }
                result = util::MaybeFuture{ inner: self.gateway_task.as_mut() } => {
                    self.gateway_task = None;
                    match result {
                        Ok((Ok((source, gateway)), external)) => {
                            if self.retry.attachment != Some((source, gateway)) {
                                self.retry = MappingRetry {
                                    attachment: Some((source, gateway)),
                                    ..Default::default()
                                };
                            }
                            self.start_mapping(source, gateway, external);
                        }
                        error => {
                            self.retry.failed(Instant::now());
                            debug!(?error, "no gateway snapshot for mapping");
                        }
                    }
                }
                mapping_result = util::MaybeFuture{ inner: self.mapping_task.as_mut() } => {
                    trace!("tick: mapping ready");
                    // regardless of outcome, the task is finished, clear it
                    self.mapping_task = None;
                    self.on_mapping_result(mapping_result).await;
                }
                probe_result = util::MaybeFuture{ inner: self.probing_task.as_mut().map(|(fut, _rec)| fut) } => {
                    trace!("tick: probe ready");
                    // retrieve the receivers and clear the task
                    let receivers = self.probing_task.take().expect("is some").1;
                    let probe_result = probe_result.map_err(|e| e!(ProbeError::Join { is_panic: e.is_panic(), is_cancelled: e.is_cancelled() }));
                    self.on_probe_result(probe_result, receivers);
                }
                Some(event) = self.current_mapping.next() => {
                    trace!("tick: mapping event {event:?}");
                    match event {
                        current_mapping::Event::Renew { external_ip, external_port } | current_mapping::Event::Expired { external_ip, external_port } => {
                            self.publish_status();
                            self.get_mapping(Some((external_ip, external_port)));
                        },
                    }

                }
            }
        }
    }

    fn on_probe_result(
        &mut self,
        result: Result<Probe, ProbeError>,
        receivers: Vec<oneshot::Sender<ProbeResult>>,
    ) {
        let result = result.map(|probe| {
            self.full_probe.update(probe, &self.metrics);
            self.full_probe.clear_disabled(&self.config);
            let output = self.full_probe.output_for_config(&self.config);
            self.publish_status();
            trace!(?output, "probe output");
            output
        });
        for tx in receivers {
            // ignore the error. If the receiver is no longer there we don't really care
            let _ = tx.send(result.clone());
        }
    }

    async fn on_mapping_result(
        &mut self,
        result: Result<MappingAttemptOutcome, tokio::task::JoinError>,
    ) {
        match result {
            Ok(MappingAttemptOutcome {
                epoch,
                result: Ok(mapping),
                probe,
                clear_upnp_gateway,
            }) => {
                if epoch != self.network_epoch {
                    if let Err(e) = mapping.release().await {
                        debug!("failed to release stale-epoch mapping: {e}");
                    }
                    self.publish_status();
                    return;
                }
                if let Some(probe) = probe {
                    self.full_probe.update(probe, &self.metrics);
                    self.full_probe.clear_disabled(&self.config);
                }
                if clear_upnp_gateway {
                    self.full_probe.last_upnp_gateway_addr = None;
                }
                if self.local_port.is_none() || !self.config.allows(mapping.protocol()) {
                    if let Err(e) = mapping.release().await {
                        debug!("failed to release obsolete mapping: {e}");
                    }
                    self.publish_status();
                    return;
                }
                self.retry = MappingRetry::default();
                self.current_mapping.update(Some(mapping));
                self.publish_status();
            }
            Ok(MappingAttemptOutcome {
                epoch,
                result: Err(e),
                probe,
                clear_upnp_gateway,
            }) => {
                if epoch != self.network_epoch {
                    self.publish_status();
                    return;
                }
                if let Some(probe) = probe {
                    self.full_probe.update(probe, &self.metrics);
                    self.full_probe.clear_disabled(&self.config);
                }
                if clear_upnp_gateway {
                    self.full_probe.last_upnp_gateway_addr = None;
                }
                debug!("failed to get a port mapping {e}");
                self.metrics.mapping_failures.inc();
                self.retry.failed(Instant::now());
                // A partial renewal may already have released its allocation.
                // Conservatively withdraw and release any earlier owned lease.
                self.invalidate_mapping().await;
            }
            Err(e) => {
                debug!("failed to get a port mapping {e}");
                self.metrics.mapping_failures.inc();
                self.retry.failed(Instant::now());
                // A partial renewal may already have released its allocation.
                // Conservatively withdraw and release any earlier owned lease.
                self.invalidate_mapping().await;
            }
        }
    }

    async fn handle_msg(&mut self, msg: Message) {
        match msg {
            Message::ProcureMapping => self.update_local_port(self.local_port).await,
            Message::NetworkChanged => {
                self.network_epoch = self.network_epoch.wrapping_add(1);
                self.retry = MappingRetry::default();
                self.full_probe = Probe::expired();
                self.cancel_probing_task();
                self.gateway_task = None;
                let _ = self.cancel_mapping_task().await;
                self.publish_status();
                self.update_local_port(self.local_port).await;
            }
            Message::Deactivate { completed } => {
                self.update_local_port(None).await;
                let _ = completed.send(());
            }
            Message::UpdateLocalPort { local_port } => self.update_local_port(local_port).await,
            Message::Probe { result_tx } => self.probe_request(result_tx),
            Message::UpdateConfig {
                enable_upnp,
                enable_pcp,
                enable_nat_pmp,
                completed,
            } => {
                self.update_config(enable_upnp, enable_pcp, enable_nat_pmp)
                    .await;
                if let Some(tx) = completed {
                    let _ = tx.send(());
                }
            }
        }
    }

    async fn update_config(&mut self, enable_upnp: bool, enable_pcp: bool, enable_nat_pmp: bool) {
        let next = Config {
            enable_upnp,
            enable_pcp,
            enable_nat_pmp,
            protocol: self.config.protocol,
        };
        if next == self.config {
            return;
        }
        let added_protocol = (next.enable_upnp && !self.config.enable_upnp)
            || (next.enable_pcp && !self.config.enable_pcp)
            || (next.enable_nat_pmp && !self.config.enable_nat_pmp);

        self.config = next;
        self.full_probe.clear_disabled(&self.config);
        self.cancel_probing_task();

        if !self.config.any_enabled() {
            self.retry = MappingRetry::default();
            self.full_probe = Probe::expired();
            self.gateway_task = None;
            self.cancel_and_invalidate_mapping().await;
            return;
        }

        let active_still_allowed = self
            .current_mapping
            .active_protocol()
            .is_some_and(|proto| self.config.allows(proto));

        if active_still_allowed {
            // Keep the active lease uninterrupted; if an in-flight renewal was active,
            // restart it under the updated config so the lease does not lapse into expiry.
            let had_inflight_gateway = self.gateway_task.take().is_some();
            let had_inflight_mapping = self.cancel_mapping_task().await;
            self.publish_status();
            if had_inflight_gateway || had_inflight_mapping {
                self.get_mapping(self.current_mapping.external());
            }
            return;
        }

        // Either there is no active mapping, or the active mapping's protocol was just disabled.
        self.retry = MappingRetry::default();
        self.gateway_task = None;
        if self.current_mapping.external().is_some() {
            self.cancel_and_invalidate_mapping().await;
        } else {
            let _ = self.cancel_mapping_task().await;
            self.publish_status();
        }
        if added_protocol {
            if let Some(in_the_past) = self
                .full_probe
                .last_probe
                .checked_sub(UNAVAILABILITY_TRUST_DURATION)
            {
                self.full_probe.last_probe = in_the_past;
            } else {
                self.full_probe.attachment = None;
            }
        }
        self.get_mapping(None);
    }

    /// Updates the local port of the port mapping service.
    ///
    /// If the port changed, any port mapping task is cancelled. If the new port is some, it will
    /// start a new port mapping task (provided at least one protocol is enabled).
    async fn update_local_port(&mut self, local_port: Option<NonZeroU16>) {
        // ignore requests to update the local port in a way that does not produce a change
        if local_port != self.local_port {
            self.retry = MappingRetry::default();
            // Cancelling a blocking snapshot only discards its result; the
            // worker never sends packets or owns a lease.
            self.gateway_task = None;
            if local_port.is_none() {
                self.cancel_probing_task();
            }
            self.metrics.local_port_updates.inc();
            let old_port = std::mem::replace(&mut self.local_port, local_port);

            let did_cancel = self.cancel_mapping_task().await;

            if did_cancel {
                debug!(
                    "canceled mapping task due to local port update. Old: {:?} New: {:?}",
                    old_port, self.local_port
                )
            }

            // get the current external port if any to try to get it again
            let external_addr = self.current_mapping.external();

            // since the port has changed, the current mapping is no longer valid and should be
            // released
            if external_addr.is_some() {
                self.invalidate_mapping().await;
            }

            // start a new mapping task to account for the new port if necessary
            self.get_mapping(external_addr);
        } else if self.current_mapping.external().is_none() {
            // if the local port has not changed, but there is no active mapping try to get one
            self.get_mapping(None)
        }
    }

    fn lookup_gateway(&self) -> Option<Result<(Ipv4Addr, Ipv4Addr), ProbeError>> {
        #[cfg(test)]
        if let Some(override_result) = &self.gateway_override {
            return Some(override_result.clone());
        }
        None
    }

    fn get_mapping(&mut self, external_addr: Option<(Ipv4Addr, NonZeroU16)>) {
        // Stay completely idle with zero packets when all protocols are disabled or no local port is bound.
        if !self.config.any_enabled() || self.local_port.is_none() {
            return;
        }
        // Same-port requests share the in-progress acquisition or renewal. A
        // different port takes the cancellation and release path first.
        // Renewals and expirations carry their previous external address.
        if self.mapping_task.is_some()
            || self.gateway_task.is_some()
            || (external_addr.is_none() && self.retry.cooling(Instant::now()))
        {
            return;
        }
        self.metrics.mapping_attempts.inc();
        if let Some(overridden) = self.lookup_gateway() {
            self.gateway_task = Some(AbortOnDropHandle::new(tokio::spawn(async move {
                (overridden, external_addr)
            })));
            return;
        }
        self.gateway_task = Some(AbortOnDropHandle::new(tokio::task::spawn_blocking(
            move || (ip_and_gateway(), external_addr),
        )));
    }

    fn start_mapping(
        &mut self,
        local_ip: Ipv4Addr,
        gateway: Ipv4Addr,
        external_addr: Option<(Ipv4Addr, NonZeroU16)>,
    ) {
        let Some(local_port) = self.local_port else {
            return;
        };
        if !self.config.any_enabled() {
            return;
        }

        let attachment = (local_ip, gateway);
        let attachment_matches = self.full_probe.attachment == Some(attachment);
        let probe_snapshot = ProbeSnapshot {
            needs_probe: !self.full_probe.has_fresh_probe_for(attachment, &self.config),
            output: if attachment_matches {
                self.full_probe.output_for_config(&self.config)
            } else {
                ProbeOutput {
                    upnp: false,
                    pcp: false,
                    nat_pmp: false,
                }
            },
            known_upnp_gateway: if attachment_matches && self.config.enable_upnp {
                self.full_probe
                    .last_upnp_gateway_addr
                    .as_ref()
                    .filter(|(_, seen)| *seen + AVAILABILITY_TRUST_DURATION > Instant::now())
                    .map(|(gw, _)| gw.clone())
            } else {
                None
            },
        };

        let config = self.config.clone();
        let preferred_protocol = self.current_mapping.active_protocol();
        let probe_jitter = self.probe_jitter;
        let epoch = self.network_epoch;
        let metrics = self.metrics.clone();

        debug!("getting a port mapping for {local_ip}:{local_port} -> {external_addr:?}");
        self.mapping_task = Some(AbortOnDropHandle::new(tokio::spawn(
            acquire_mapping_with_fallback(
                epoch,
                config,
                local_ip,
                local_port,
                gateway,
                external_addr,
                preferred_protocol,
                probe_snapshot,
                probe_jitter,
                metrics,
            )
            .instrument(info_span!("portmapper.acquire")),
        )));
    }

    /// Handles a probe request.
    ///
    /// If there is a task getting a probe, the receiver will be added with any other waiting for a
    /// result. If no probe is underway, a result can be returned immediately if it's still
    /// considered valid. Otherwise, a new probe task will be started.
    fn probe_request(&mut self, result_tx: oneshot::Sender<Result<ProbeOutput, ProbeError>>) {
        if !self.config.any_enabled() {
            let _ = result_tx.send(Ok(ProbeOutput {
                upnp: false,
                pcp: false,
                nat_pmp: false,
            }));
            return;
        }
        match self.probing_task.as_mut() {
            Some((_task_handle, receivers)) => receivers.push(result_tx),
            None => {
                let (local_ip, gateway) = match self.lookup_gateway().unwrap_or_else(ip_and_gateway)
                {
                    Ok(ip_and_gw) => ip_and_gw,
                    Err(e) => {
                        debug!("could not start probe: {e}");
                        let _ = result_tx.send(Err(e));
                        return;
                    }
                };

                let attachment = (local_ip, gateway);
                if self.full_probe.has_fresh_probe_for(attachment, &self.config) {
                    let probe_output = self.full_probe.output_for_config(&self.config);
                    let _ = result_tx.send(Ok(probe_output));
                    return;
                }

                self.metrics.probes_started.inc();
                let current_output = if self.full_probe.attachment == Some(attachment) {
                    self.full_probe.output_for_config(&self.config)
                } else {
                    ProbeOutput {
                        upnp: false,
                        pcp: false,
                        nat_pmp: false,
                    }
                };
                let config = self.config.clone();
                let metrics = self.metrics.clone();
                let handle = tokio::spawn(
                    async move {
                        Probe::from_output(config, current_output, local_ip, gateway, metrics).await
                    }
                    .instrument(info_span!("portmapper.probe")),
                );
                let receivers = vec![result_tx];
                self.probing_task = Some((AbortOnDropHandle::new(handle), receivers));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn acquire_mapping_with_fallback(
    epoch: u64,
    config: Config,
    local_ip: Ipv4Addr,
    local_port: NonZeroU16,
    gateway: Ipv4Addr,
    external_addr: Option<(Ipv4Addr, NonZeroU16)>,
    preferred_protocol: Option<MappingProtocol>,
    probe_snapshot: ProbeSnapshot,
    probe_jitter: Duration,
    metrics: Arc<Metrics>,
) -> MappingAttemptOutcome {
    if external_addr.is_none() && !probe_jitter.is_zero() {
        tokio::time::sleep(probe_jitter).await;
    }

    let enabled = config.enabled_protocols();
    if enabled.is_empty() {
        return MappingAttemptOutcome {
            epoch,
            result: Err(e!(mapping::Error::NoAvailableProtocol)),
            probe: None,
            clear_upnp_gateway: false,
        };
    }

    // Fast path: when only a single protocol is enabled, call it directly without an extra probe round-trip.
    if enabled.len() == 1 {
        let proto = enabled[0];
        let used_cached_upnp =
            proto == MappingProtocol::Upnp && probe_snapshot.known_upnp_gateway.is_some();
        let res = try_single_protocol(
            proto,
            config.protocol,
            local_ip,
            local_port,
            gateway,
            external_addr,
            probe_snapshot.known_upnp_gateway,
        )
        .await;
        let clear_upnp_gateway = used_cached_upnp && res.is_err();
        return MappingAttemptOutcome {
            epoch,
            result: res,
            probe: None,
            clear_upnp_gateway,
        };
    }

    // Renewal fast path: try renewing on the currently active protocol first if still enabled.
    let mut failed_renewal_proto = None;
    let mut clear_upnp_gateway = false;
    if external_addr.is_some()
        && let Some(active_proto) = preferred_protocol
        && config.allows(active_proto)
    {
        let used_cached_upnp =
            active_proto == MappingProtocol::Upnp && probe_snapshot.known_upnp_gateway.is_some();
        match try_single_protocol(
            active_proto,
            config.protocol,
            local_ip,
            local_port,
            gateway,
            external_addr,
            probe_snapshot.known_upnp_gateway.clone(),
        )
        .await
        {
            Ok(mapping) => {
                return MappingAttemptOutcome {
                    epoch,
                    result: Ok(mapping),
                    probe: None,
                    clear_upnp_gateway: false,
                };
            }
            Err(_) => {
                failed_renewal_proto = Some(active_proto);
                if used_cached_upnp {
                    clear_upnp_gateway = true;
                }
            }
        }
    }

    // Multi-protocol discovery: run a scoped probe strictly over enabled protocols when needed.
    let mut probe_output = probe_snapshot.output;
    let mut known_upnp_gateway = if clear_upnp_gateway {
        None
    } else {
        probe_snapshot.known_upnp_gateway
    };
    let mut updated_probe = None;
    let did_probe = probe_snapshot.needs_probe;
    if did_probe {
        metrics.probes_started.inc();
        let fresh =
            Probe::from_output(config.clone(), probe_output.clone(), local_ip, gateway, metrics)
                .await;
        let fresh_out = fresh.output_for_config(&config);
        probe_output = ProbeOutput {
            upnp: probe_output.upnp || fresh_out.upnp,
            pcp: probe_output.pcp || fresh_out.pcp,
            nat_pmp: probe_output.nat_pmp || fresh_out.nat_pmp,
        };
        if let Some((gw, _)) = &fresh.last_upnp_gateway_addr {
            known_upnp_gateway = Some(gw.clone());
            clear_upnp_gateway = false;
        }
        updated_probe = Some(fresh);
    }

    // Build ordered attempt list strictly honoring PCP -> NAT-PMP -> UPnP.
    let mut order = Vec::with_capacity(3);
    for proto in [
        MappingProtocol::Pcp,
        MappingProtocol::NatPmp,
        MappingProtocol::Upnp,
    ] {
        if !config.allows(proto) {
            continue;
        }
        // Avoid retrying the same protocol immediately when its renewal just failed without a fresh probe.
        if !did_probe && failed_renewal_proto == Some(proto) {
            continue;
        }
        let available = match proto {
            MappingProtocol::Pcp => probe_output.pcp,
            MappingProtocol::NatPmp => probe_output.nat_pmp,
            MappingProtocol::Upnp => probe_output.upnp,
        };
        if available {
            order.push(proto);
        }
    }

    // If a fresh probe on this exact gateway confirmed none of the enabled protocols answered,
    // stop here instead of duplicating packets in the same attempt.
    if order.is_empty() {
        return MappingAttemptOutcome {
            epoch,
            result: Err(e!(mapping::Error::NoAvailableProtocol)),
            probe: updated_probe,
            clear_upnp_gateway,
        };
    }

    let mut last_err = None;
    for proto in order {
        let req_external = if preferred_protocol == Some(proto) {
            external_addr
        } else {
            None
        };
        let used_cached_upnp = proto == MappingProtocol::Upnp && known_upnp_gateway.is_some();
        match try_single_protocol(
            proto,
            config.protocol,
            local_ip,
            local_port,
            gateway,
            req_external,
            known_upnp_gateway.clone(),
        )
        .await
        {
            Ok(mapping) => {
                return MappingAttemptOutcome {
                    epoch,
                    result: Ok(mapping),
                    probe: updated_probe,
                    clear_upnp_gateway,
                };
            }
            Err(err) => {
                if used_cached_upnp {
                    clear_upnp_gateway = true;
                }
                debug!(?proto, "port mapping attempt failed, trying next enabled protocol: {err}");
                last_err = Some(err);
            }
        }
    }

    MappingAttemptOutcome {
        epoch,
        result: Err(last_err.unwrap_or_else(|| e!(mapping::Error::NoAvailableProtocol))),
        probe: updated_probe,
        clear_upnp_gateway,
    }
}

async fn try_single_protocol(
    proto: MappingProtocol,
    transport_protocol: Protocol,
    local_ip: Ipv4Addr,
    local_port: NonZeroU16,
    gateway: Ipv4Addr,
    external_addr: Option<(Ipv4Addr, NonZeroU16)>,
    known_upnp_gateway: Option<upnp::Gateway>,
) -> Result<mapping::Mapping, mapping::Error> {
    match proto {
        MappingProtocol::Pcp => {
            mapping::Mapping::new_pcp(transport_protocol, local_ip, local_port, gateway, external_addr)
                .instrument(info_span!("pcp"))
                .await
        }
        MappingProtocol::NatPmp => {
            mapping::Mapping::new_nat_pmp(
                transport_protocol,
                local_ip,
                local_port,
                gateway,
                external_addr,
            )
            .instrument(info_span!("pmp"))
            .await
        }
        MappingProtocol::Upnp => {
            let external_port = external_addr.map(|(_addr, port)| port);
            mapping::Mapping::new_upnp(
                transport_protocol,
                local_ip,
                local_port,
                gateway,
                known_upnp_gateway,
                external_port,
            )
            .instrument(info_span!("upnp"))
            .await
        }
    }
}

/// Validates an external IPv4 address returned by a router port-mapping protocol.
pub(crate) fn is_valid_external_ipv4(ip: Ipv4Addr) -> bool {
    !ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        && !is_excluded_virtual_ip(IpAddr::V4(ip))
}

/// Gets the local ip and gateway address for port mapping.
fn ip_and_gateway() -> Result<(Ipv4Addr, Ipv4Addr), ProbeError> {
    let Some(HomeRouter { gateway, my_ip }) = HomeRouter::new() else {
        return Err(e!(ProbeError::NoGateway));
    };

    let IpAddr::V4(gateway) = gateway else {
        return Err(e!(ProbeError::Ipv6Gateway));
    };
    if gateway.is_unspecified()
        || gateway.is_loopback()
        || is_excluded_virtual_ip(IpAddr::V4(gateway))
    {
        return Err(e!(ProbeError::NoGateway));
    }

    let local_ip = match my_ip {
        Some(IpAddr::V4(ip))
            if !ip.is_unspecified()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_multicast()
                && !is_excluded_virtual_ip(IpAddr::V4(ip)) =>
        {
            ip
        }
        other => {
            debug!("no non-virtual IPv4 source address suitable for port mapping found ({other:?})");
            return Err(e!(ProbeError::NoGateway));
        }
    };

    Ok((local_ip, gateway))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_failures_have_bounded_jitter() {
        let mut retry = MappingRetry::default();
        let now = Instant::now();
        for upper in [15, 30, 60, 120, 240, 240] {
            retry.failed(now);
            assert!(retry.cooling(now + Duration::from_secs(upper / 2 - 1)));
            assert!(!retry.cooling(now + Duration::from_secs(upper)));
        }
    }

    #[tokio::test]
    async fn negative_result_blocks_recurring_procure_only() {
        let (_tx, rx) = mpsc::channel(1);
        let (mut service, _, _) =
            Service::new(Config::default(), rx, Default::default(), Duration::ZERO);
        service.local_port = NonZeroU16::new(4321);
        service.retry.failed(Instant::now());
        service.handle_msg(Message::ProcureMapping).await;
        assert_eq!(service.metrics.mapping_attempts.get(), 0);
        service.handle_msg(Message::NetworkChanged).await;
        assert_eq!(service.metrics.mapping_attempts.get(), 1);
        assert!(service.gateway_task.is_some());
        service.update_local_port(None).await;
        assert!(service.gateway_task.is_none());
        assert!(!service.retry.cooling(Instant::now()));
    }

    #[tokio::test]
    async fn repeated_procure_and_expiry_keep_the_pending_mapping_task() {
        let (_tx, rx) = mpsc::channel(1);
        let metrics = Arc::new(Metrics::default());
        let (mut service, _watcher, _status) =
            Service::new(Config::default(), rx, metrics.clone(), Duration::ZERO);
        let port = NonZeroU16::new(12345).unwrap();
        service.local_port = Some(port);
        let task = tokio::spawn(std::future::pending());
        let id = task.id();
        service.mapping_task = Some(AbortOnDropHandle::new(task));

        service.handle_msg(Message::ProcureMapping).await;
        assert_eq!(
            service.mapping_task.as_ref().unwrap().abort_handle().id(),
            id
        );

        // Renewal and expiry both request a mapping with the old external address.
        service.get_mapping(Some((Ipv4Addr::LOCALHOST, port)));
        assert_eq!(
            service.mapping_task.as_ref().unwrap().abort_handle().id(),
            id
        );
        assert_eq!(metrics.mapping_attempts.get(), 0);
    }

    #[test]
    fn protocol_priority_order_is_pcp_then_nat_pmp_then_upnp() {
        assert_eq!(
            Config::default().enabled_protocols(),
            vec![
                MappingProtocol::Pcp,
                MappingProtocol::NatPmp,
                MappingProtocol::Upnp
            ]
        );
        assert_eq!(
            Config {
                enable_upnp: true,
                enable_pcp: false,
                enable_nat_pmp: true,
                protocol: Protocol::Tcp,
            }
            .enabled_protocols(),
            vec![MappingProtocol::NatPmp, MappingProtocol::Upnp]
        );
        assert!(
            Config {
                enable_upnp: false,
                enable_pcp: false,
                enable_nat_pmp: false,
                protocol: Protocol::Udp,
            }
            .enabled_protocols()
            .is_empty()
        );
    }

    #[tokio::test]
    async fn all_disabled_config_stays_silent_with_zero_attempts() {
        let (_tx, rx) = mpsc::channel(4);
        let metrics = Arc::new(Metrics::default());
        let config = Config {
            enable_upnp: false,
            enable_pcp: false,
            enable_nat_pmp: false,
            protocol: Protocol::Udp,
        };
        let (mut service, _watcher, status) =
            Service::new(config, rx, metrics.clone(), Duration::ZERO);
        service.gateway_override = Some(Ok((
            Ipv4Addr::new(192, 168, 1, 10),
            Ipv4Addr::new(192, 168, 1, 1),
        )));
        service
            .handle_msg(Message::UpdateLocalPort {
                local_port: NonZeroU16::new(40000),
            })
            .await;
        service.handle_msg(Message::ProcureMapping).await;
        service.handle_msg(Message::NetworkChanged).await;
        assert_eq!(metrics.mapping_attempts.get(), 0);
        assert!(service.gateway_task.is_none());
        assert!(service.mapping_task.is_none());
        assert_eq!(*status.borrow(), MappingStatus::default());
    }

    #[tokio::test]
    async fn update_config_preserves_unrelated_lease_and_releases_when_disabled() {
        let (_tx, rx) = mpsc::channel(4);
        let (mut service, watcher, status) =
            Service::new(Config::default(), rx, Default::default(), Duration::ZERO);
        service.local_port = NonZeroU16::new(40001);
        let mapping = mapping::Mapping::NatPmp(nat_pmp::Mapping::test_fake(
            Ipv4Addr::new(203, 0, 113, 10),
            NonZeroU16::new(50001).unwrap(),
            Ipv4Addr::new(192, 168, 1, 10),
            NonZeroU16::new(40001).unwrap(),
            Ipv4Addr::LOCALHOST,
        ));
        service.current_mapping.update(Some(mapping));
        service.publish_status();
        assert_eq!(
            *status.borrow(),
            MappingStatus {
                active_protocol: Some(MappingProtocol::NatPmp),
                external_address: Some(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 10), 50001)),
                last_probe: None,
            }
        );

        // Disabling UPnP and PCP while NAT-PMP stays enabled must preserve the active NAT-PMP lease.
        let (done_tx, done_rx) = oneshot::channel();
        service
            .handle_msg(Message::UpdateConfig {
                enable_upnp: false,
                enable_pcp: false,
                enable_nat_pmp: true,
                completed: Some(done_tx),
            })
            .await;
        done_rx.await.unwrap();
        assert_eq!(
            status.borrow().active_protocol,
            Some(MappingProtocol::NatPmp)
        );
        assert_eq!(
            *watcher.borrow(),
            Some(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 10), 50001))
        );

        // Disabling NAT-PMP (all off) must release the lease immediately and clear both watchers.
        let (done_tx, done_rx) = oneshot::channel();
        service
            .handle_msg(Message::UpdateConfig {
                enable_upnp: false,
                enable_pcp: false,
                enable_nat_pmp: false,
                completed: Some(done_tx),
            })
            .await;
        done_rx.await.unwrap();
        assert_eq!(*status.borrow(), MappingStatus::default());
        assert_eq!(*watcher.borrow(), None);
        assert!(service.gateway_task.is_none());
        assert!(service.mapping_task.is_none());
    }

    #[tokio::test]
    async fn network_changed_clears_full_probe_cache() {
        let (_tx, rx) = mpsc::channel(4);
        let (mut service, _watcher, _status) =
            Service::new(Config::default(), rx, Default::default(), Duration::ZERO);
        let now = Instant::now();
        service.full_probe.attachment = Some((
            Ipv4Addr::new(192, 168, 1, 10),
            Ipv4Addr::new(192, 168, 1, 1),
        ));
        service.full_probe.probed_upnp = true;
        service.full_probe.probed_pcp = true;
        service.full_probe.probed_nat_pmp = true;
        service.full_probe.last_pcp = Some(now);
        service.full_probe.last_nat_pmp = Some(now);
        service.handle_msg(Message::NetworkChanged).await;
        assert!(service.full_probe.attachment.is_none());
        assert!(service.full_probe.last_upnp_gateway_addr.is_none());
        assert!(service.full_probe.last_pcp.is_none());
        assert!(service.full_probe.last_nat_pmp.is_none());
        assert!(!service.full_probe.probed_upnp);
        assert!(!service.full_probe.probed_pcp);
        assert!(!service.full_probe.probed_nat_pmp);
    }

    #[tokio::test]
    async fn all_disabled_after_probe_clears_last_probe_and_status() {
        let (_tx, rx) = mpsc::channel(4);
        let (mut service, _watcher, status) =
            Service::new(Config::default(), rx, Default::default(), Duration::ZERO);
        let now = Instant::now();
        service.full_probe.attachment = Some((
            Ipv4Addr::new(192, 168, 1, 10),
            Ipv4Addr::new(192, 168, 1, 1),
        ));
        service.full_probe.probed_pcp = true;
        service.full_probe.last_pcp = Some(now);
        service.publish_status();
        assert!(status.borrow().last_probe.is_some());

        let (done_tx, done_rx) = oneshot::channel();
        service
            .handle_msg(Message::UpdateConfig {
                enable_upnp: false,
                enable_pcp: false,
                enable_nat_pmp: false,
                completed: Some(done_tx),
            })
            .await;
        done_rx.await.unwrap();
        assert_eq!(*status.borrow(), MappingStatus::default());
        assert!(service.full_probe.attachment.is_none());
    }

    #[tokio::test]
    async fn update_config_restarts_cancelled_inflight_renewal_when_active_still_allowed() {
        let (_tx, rx) = mpsc::channel(4);
        let (mut service, _watcher, _status) =
            Service::new(Config::default(), rx, Default::default(), Duration::ZERO);
        service.local_port = NonZeroU16::new(40001);
        service.gateway_override = Some(Ok((
            Ipv4Addr::new(192, 168, 1, 10),
            Ipv4Addr::new(192, 168, 1, 1),
        )));
        let mapping = mapping::Mapping::NatPmp(nat_pmp::Mapping::test_fake(
            Ipv4Addr::new(203, 0, 113, 10),
            NonZeroU16::new(50001).unwrap(),
            Ipv4Addr::new(192, 168, 1, 10),
            NonZeroU16::new(40001).unwrap(),
            Ipv4Addr::LOCALHOST,
        ));
        service.current_mapping.update(Some(mapping));
        // Simulate an in-flight renewal mapping task when an unrelated protocol is toggled off.
        service.mapping_task = Some(AbortOnDropHandle::new(tokio::spawn(async {
            std::future::pending::<MappingAttemptOutcome>().await
        })));

        let (done_tx, done_rx) = oneshot::channel();
        service
            .handle_msg(Message::UpdateConfig {
                enable_upnp: false,
                enable_pcp: true,
                enable_nat_pmp: true,
                completed: Some(done_tx),
            })
            .await;
        done_rx.await.unwrap();
        assert!(
            service.gateway_task.is_some() || service.mapping_task.is_some(),
            "in-flight renewal must be restarted instead of dropped"
        );
    }

    #[tokio::test]
    async fn network_changed_discards_stale_epoch_outcome_and_probe() {
        let (_tx, rx) = mpsc::channel(4);
        let (mut service, watcher, status) =
            Service::new(Config::default(), rx, Default::default(), Duration::ZERO);
        service.local_port = NonZeroU16::new(40001);
        let stale_epoch = service.network_epoch;
        service.handle_msg(Message::NetworkChanged).await;
        assert_ne!(service.network_epoch, stale_epoch);

        let mut stale_probe = Probe::expired();
        stale_probe.attachment = Some((
            Ipv4Addr::new(10, 0, 0, 2),
            Ipv4Addr::new(10, 0, 0, 1),
        ));
        stale_probe.probed_nat_pmp = true;
        stale_probe.last_nat_pmp = Some(Instant::now());
        let stale_mapping = mapping::Mapping::NatPmp(nat_pmp::Mapping::test_fake(
            Ipv4Addr::new(203, 0, 113, 77),
            NonZeroU16::new(50077).unwrap(),
            Ipv4Addr::new(10, 0, 0, 2),
            NonZeroU16::new(40001).unwrap(),
            Ipv4Addr::LOCALHOST,
        ));
        service
            .on_mapping_result(Ok(MappingAttemptOutcome {
                epoch: stale_epoch,
                result: Ok(stale_mapping),
                probe: Some(stale_probe),
                clear_upnp_gateway: false,
            }))
            .await;
        assert_eq!(*watcher.borrow(), None);
        assert_eq!(*status.borrow(), MappingStatus::default());
        assert!(service.full_probe.attachment.is_none());
    }

    #[tokio::test]
    async fn probe_request_uses_unavailability_cache_for_300s() {
        assert_eq!(UNAVAILABILITY_TRUST_DURATION, Duration::from_secs(300));

        let (_tx, rx) = mpsc::channel(4);
        let metrics = Arc::new(Metrics::default());
        let (mut service, _watcher, _status) =
            Service::new(Config::default(), rx, metrics.clone(), Duration::ZERO);
        let attachment = (
            Ipv4Addr::new(192, 0, 2, 10),
            Ipv4Addr::new(192, 0, 2, 1),
        );
        service.gateway_override = Some(Ok(attachment));
        service.full_probe.attachment = Some(attachment);
        service.full_probe.last_probe = Instant::now();
        service.full_probe.probed_upnp = true;
        service.full_probe.probed_pcp = true;
        service.full_probe.probed_nat_pmp = true;

        let (result_tx, result_rx) = oneshot::channel();
        service.handle_msg(Message::Probe { result_tx }).await;
        let output = result_rx
            .await
            .expect("probe result channel open")
            .expect("cached negative probe returns Ok");
        assert_eq!(
            output,
            ProbeOutput {
                upnp: false,
                pcp: false,
                nat_pmp: false,
            }
        );
        assert_eq!(
            metrics.probes_started.get(),
            0,
            "fresh negative probe cache must suppress repeat SSDP/PCP/NAT-PMP probes"
        );
        assert!(service.probing_task.is_none());
    }

    #[tokio::test]
    async fn probe_request_refreshes_immediately_after_network_changed_or_newly_enabled_protocol() {
        let attachment = (
            Ipv4Addr::new(192, 0, 2, 10),
            Ipv4Addr::new(192, 0, 2, 1),
        );

        // 1. NetworkChanged must clear the 300s negative cache so the next Probe runs immediately.
        let (_tx, rx) = mpsc::channel(4);
        let metrics = Arc::new(Metrics::default());
        let (mut service, _watcher, _status) =
            Service::new(Config::default(), rx, metrics.clone(), Duration::ZERO);
        service.gateway_override = Some(Ok(attachment));
        service.full_probe.attachment = Some(attachment);
        service.full_probe.last_probe = Instant::now();
        service.full_probe.probed_upnp = true;
        service.full_probe.probed_pcp = true;
        service.full_probe.probed_nat_pmp = true;

        service.handle_msg(Message::NetworkChanged).await;
        let (result_tx, _result_rx) = oneshot::channel();
        service.handle_msg(Message::Probe { result_tx }).await;
        assert_eq!(metrics.probes_started.get(), 1);
        assert!(service.probing_task.is_some());
        service.cancel_probing_task();

        // 2. UpdateConfig enabling a new protocol must immediately invalidate the cache for Probe.
        let (_tx2, rx2) = mpsc::channel(4);
        let metrics2 = Arc::new(Metrics::default());
        let initial_config = Config {
            enable_upnp: false,
            enable_pcp: true,
            enable_nat_pmp: false,
            protocol: Protocol::Udp,
        };
        let (mut service2, _watcher2, _status2) =
            Service::new(initial_config, rx2, metrics2.clone(), Duration::ZERO);
        service2.gateway_override = Some(Ok(attachment));
        service2.full_probe.attachment = Some(attachment);
        service2.full_probe.last_probe = Instant::now();
        service2.full_probe.probed_pcp = true;

        // Cached negative result for PCP-only config stays silent.
        let (cached_tx, cached_rx) = oneshot::channel();
        service2
            .handle_msg(Message::Probe {
                result_tx: cached_tx,
            })
            .await;
        assert_eq!(
            cached_rx.await.unwrap().unwrap(),
            ProbeOutput {
                upnp: false,
                pcp: false,
                nat_pmp: false,
            }
        );
        assert_eq!(metrics2.probes_started.get(), 0);

        // Enabling UPnP must immediately bypass the negative cache on the next Probe.
        let (done_tx, done_rx) = oneshot::channel();
        service2
            .handle_msg(Message::UpdateConfig {
                enable_upnp: true,
                enable_pcp: true,
                enable_nat_pmp: false,
                completed: Some(done_tx),
            })
            .await;
        done_rx.await.unwrap();

        let (fresh_tx, _fresh_rx) = oneshot::channel();
        service2
            .handle_msg(Message::Probe {
                result_tx: fresh_tx,
            })
            .await;
        assert_eq!(metrics2.probes_started.get(), 1);
        assert!(service2.probing_task.is_some());
        service2.cancel_probing_task();
    }
}

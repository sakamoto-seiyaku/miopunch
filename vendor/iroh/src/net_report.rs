//! Checks the network conditions from the current host.
//!
//! NetReport is responsible for finding out the network conditions of the current host, like
//! whether it is connected to the internet via IPv4 and/or IPv6, what the NAT situation is
//! etc and reachability to the configured relays.
// Based on <https://github.com/tailscale/tailscale/blob/main/net/netcheck/netcheck.go>

#![cfg_attr(wasm_browser, allow(unused))]

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Debug,
    net::SocketAddr,
    sync::Arc,
};

#[cfg(not(wasm_browser))]
use defaults::timeouts::QAD_PROBE_TIMEOUT;
use iroh_base::RelayUrl;
#[cfg(not(wasm_browser))]
use iroh_dns::dns::DnsResolver;
#[cfg(not(wasm_browser))]
use iroh_relay::{RelayConfig, quic::QuicClient};
use iroh_relay::{
    RelayMap,
    quic::{QUIC_ADDR_DISC_CLOSE_CODE, QUIC_ADDR_DISC_CLOSE_REASON},
};
use n0_error::e;
#[cfg(not(wasm_browser))]
use n0_error::stack_error;
#[cfg(not(wasm_browser))]
use n0_future::task;
use n0_future::{
    StreamExt,
    task::AbortOnDropHandle,
    time::{self, Duration, Instant},
};
use n0_watcher::{Watchable, Watcher};
use tokio_util::sync::CancellationToken;
use tracing::{Level, debug, event, trace};

#[cfg(not(wasm_browser))]
use crate::socket::transports::QadSubmission;

use self::reportgen::{ProbeFinished, ProbeReport};
#[cfg(not(wasm_browser))]
use self::reportgen::{QadProbeReport, SocketState};
#[cfg_attr(not(feature = "unstable-net-report"), allow(unreachable_pub))]
pub use self::{
    // exported primarily for use in documentation
    defaults::timeouts::TIMEOUT,
    metrics::Metrics,
    probes::Probe,
    report::{RelayLatencies, Report},
};
pub(crate) use self::{
    options::Options,
    reportgen::{IfStateDetails, QuicConfig},
};

/// Pre-observed main-socket UDP external mappings discovered via canary-vetted
/// STUN before `net_report` runs overseas QAD probes on the main QUIC port.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PreObservedUdp {
    pub(crate) v4: Option<(std::net::SocketAddrV4, Option<bool>)>,
    pub(crate) v6: Option<(std::net::SocketAddrV6, Option<bool>)>,
}

mod defaults;
mod metrics;
mod options;
mod probes;
#[cfg(not(wasm_browser))]
#[path = "net_report_qad.rs"]
mod qad_round;
mod report;
mod reportgen;

#[cfg(not(wasm_browser))]
#[allow(missing_docs)]
#[stack_error(derive, add_meta)]
#[non_exhaustive]
enum QadProbeError {
    #[error("Relay destination is excluded from physical UDP")]
    ExcludedAddress,
    #[error("Failed to resolve relay address")]
    GetRelayAddr {
        source: self::reportgen::GetRelayAddrError,
    },
    #[error("Missing host in relay URL")]
    MissingHost,
    #[error("QUIC connection failed")]
    Quic { source: iroh_relay::quic::Error },
    #[error("Receiver dropped")]
    ReceiverDropped,
}

/// Configuration for the net report component.
///
/// Controls which probes and checks are performed when generating network reports.
/// All options default to `true`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct NetReportConfig {
    /// Run HTTPS latency probes against relay servers.
    ///
    /// HTTPS latency probes perform an empty HTTPS GET request to each configured
    /// relay server and measure latency.
    ///
    /// They are performed in addition to the QUIC address discovery (QAD) probes.
    /// In networks that do not allow QUIC traffic, they are the only way to detect
    /// relay latencies and thus the preferred relay.
    ///
    /// Disabling them is harmless on networks that do allow QUIC traffic, but will
    /// completely prevent finding the home relay on networks that do block QUIC.
    pub https_probes: bool,

    /// Check for captive portals when generating the first report.
    ///
    /// This is done by accessing a well-known URL that is available on each relay
    /// server, `/generate_204`. If a GET request to this URL returns anything else
    /// but a 204 No Content response, we assume we are behind a captive portal.
    ///
    /// When we have detected that we are behind a captive portal, we try to contact
    /// the relay servers more frequently in case the captive portal status changes.
    pub captive_portal_check: bool,
}

impl NetReportConfig {
    /// Creates a minimal configuration that disables all optional probes and checks.
    pub fn minimal() -> Self {
        Self {
            https_probes: false,
            captive_portal_check: false,
        }
    }
}

impl Default for NetReportConfig {
    fn default() -> Self {
        Self {
            https_probes: true,
            captive_portal_check: true,
        }
    }
}

const FULL_REPORT_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Client to run net_reports.
#[derive(Debug)]
pub(crate) struct Client {
    #[cfg(not(wasm_browser))]
    socket_state: SocketState,
    metrics: Arc<Metrics>,
    probes: BTreeSet<Probe>,
    relay_map: RelayMap,
    #[cfg(not(wasm_browser))]
    qad_conns: QadConns,
    #[cfg(not(wasm_browser))]
    tls_config: rustls::ClientConfig,
    /// Whether to check for captive portals.
    captive_portal_check: bool,
    /// Policy controlling permitted relay uses and signaling priority groups.
    relay_resource_policy: crate::endpoint::RelayResourcePolicy,
    /// A collection of previously generated reports.
    ///
    /// Sometimes it is useful to look at past reports to decide what to do.
    reports: Reports,
}

#[cfg(not(wasm_browser))]
#[derive(Debug, Default)]
struct QadConns {
    // Explicit observation-only maps still require fresh samples every round.
    // Routine rounds may stop after two independent successes per family.
    incremental_sample: bool,
    v4: Option<(RelayUrl, QadConn)>,
    v6: Option<(RelayUrl, QadConn)>,
}

#[cfg(not(wasm_browser))]
impl QadConns {
    fn clear(&mut self) {
        if let Some((_, conn)) = self.v4.take() {
            conn.conn
                .close(QUIC_ADDR_DISC_CLOSE_CODE, QUIC_ADDR_DISC_CLOSE_REASON);
        }
        if let Some((_, conn)) = self.v6.take() {
            conn.conn
                .close(QUIC_ADDR_DISC_CLOSE_CODE, QUIC_ADDR_DISC_CLOSE_REASON);
        }
    }

    fn current_v4(&self) -> Option<ProbeReport> {
        if let Some((_, ref conn)) = self.v4
            && let Some(mut r) = conn.observer.get()
        {
            // grab latest rtt

            use noq_proto::PathId;
            if let Some(latency) = conn.conn.rtt(PathId::ZERO) {
                r.latency = latency;
            }
            return Some(ProbeReport::QadIpv4(r));
        }
        None
    }

    fn current_v6(&self) -> Option<ProbeReport> {
        if let Some((_, ref conn)) = self.v6
            && let Some(mut r) = conn.observer.get()
        {
            // grab latest rtt

            use noq_proto::PathId;
            if let Some(latency) = conn.conn.rtt(PathId::ZERO) {
                r.latency = latency;
            }
            return Some(ProbeReport::QadIpv6(r));
        }
        None
    }

    fn watch_v4(&self) -> impl n0_future::Stream<Item = Option<QadProbeReport>> + Unpin + use<> {
        let watcher = self.v4.as_ref().map(|(_url, conn)| conn.observer.watch());

        if let Some(watcher) = watcher {
            watcher.stream_updates_only().boxed()
        } else {
            n0_future::stream::empty().boxed()
        }
    }

    fn watch_v6(&self) -> impl n0_future::Stream<Item = Option<QadProbeReport>> + Unpin + use<> {
        let watcher = self.v6.as_ref().map(|(_url, conn)| conn.observer.watch());
        if let Some(watcher) = watcher {
            watcher.stream_updates_only().boxed()
        } else {
            n0_future::stream::empty().boxed()
        }
    }
}

#[cfg(not(wasm_browser))]
#[derive(Debug)]
struct QadConn {
    conn: noq::Connection,
    observer: Watchable<Option<QadProbeReport>>,
    _handle: AbortOnDropHandle<Option<()>>,
}

#[derive(Debug)]
struct Reports {
    /// Do a full relay scan, even if last is `Some`.
    next_full: bool,
    /// Some previous reports.
    prev: BTreeMap<Instant, Report>,
    /// Most recent report.
    last: Option<Report>,
    /// Time of last full (non-incremental) report.
    last_full: Instant,
}

impl Default for Reports {
    fn default() -> Self {
        Self {
            next_full: true,
            prev: Default::default(),
            last: Default::default(),
            last_full: Instant::now(),
        }
    }
}

impl Client {
    /// Creates a new net_report client.
    pub(crate) fn new(
        #[cfg(not(wasm_browser))] dns_resolver: DnsResolver,
        relay_map: RelayMap,
        opts: Options,
        metrics: Arc<Metrics>,
    ) -> Self {
        #[cfg(not(wasm_browser))]
        iroh_relay::client::set_dial_ip_filter(netwatch::interfaces::is_excluded_virtual_ip);
        let probes = opts.as_protocols();

        #[cfg(not(wasm_browser))]
        let quic_client = opts.quic_config.map(|c| c.client);

        #[cfg(not(wasm_browser))]
        let socket_state = SocketState {
            quic_client,
            dns_resolver,
            proxy_url: opts.proxy_url,
        };

        Client {
            #[cfg(not(wasm_browser))]
            socket_state,
            metrics,
            reports: Reports::default(),
            probes,
            relay_map,
            #[cfg(not(wasm_browser))]
            qad_conns: QadConns::default(),
            #[cfg(not(wasm_browser))]
            tls_config: opts.tls_config,
            captive_portal_check: opts.user_config.captive_portal_check,
            relay_resource_policy: opts.relay_resource_policy,
        }
    }

    #[cfg(not(wasm_browser))]
    pub(crate) fn set_incremental_sample(&mut self, incremental: bool) {
        self.qad_conns.incremental_sample = incremental;
    }

    /// Generates a [`Report`].
    ///
    /// Look at [`Options`] for the different configuration options.
    pub(crate) async fn get_report(
        &mut self,
        if_state: IfStateDetails,
        is_major: bool,
        shutdown_token: CancellationToken,
    ) -> Report {
        self.get_report_with_updates(if_state, is_major, shutdown_token, |_| {})
            .await
    }

    /// Generates a [`Report`], optionally delivering a partial preview once the faster
    /// address family finishes periodic QAD while the slower family continues in the
    /// same round and cancellation scope.
    pub(crate) async fn get_report_with_updates(
        &mut self,
        if_state: IfStateDetails,
        is_major: bool,
        shutdown_token: CancellationToken,
        on_partial: impl FnMut(Report),
    ) -> Report {
        self.get_report_with_pre_observed(
            if_state,
            is_major,
            PreObservedUdp::default(),
            shutdown_token,
            on_partial,
        )
        .await
    }

    pub(crate) async fn get_report_with_pre_observed(
        &mut self,
        if_state: IfStateDetails,
        is_major: bool,
        #[cfg_attr(wasm_browser, allow(unused_variables))] pre_observed: PreObservedUdp,
        shutdown_token: CancellationToken,
        #[cfg_attr(wasm_browser, allow(unused_mut, unused_variables))] mut on_partial: impl FnMut(
            Report,
        ),
    ) -> Report {
        let now = Instant::now();

        let mut do_full = is_major
            || self.reports.next_full
            || now.duration_since(self.reports.last_full) > FULL_REPORT_INTERVAL;

        debug!(%do_full, "net_report starting");

        // If the last report had a captive portal and reported no UDP access,
        // it's possible that we didn't get a useful net_report due to the
        // captive portal blocking us. If so, make this report a full (non-incremental) one.
        if !do_full
            && let Some(ref last) = self.reports.last
            && !last.has_udp()
            && last.captive_portal == Some(true)
        {
            do_full = true;
        }
        if do_full {
            self.reports.last = None; // causes ProbePlan::new below to do a full (initial) plan
            self.reports.next_full = false;
            self.reports.last_full = now;
            self.metrics.reports_full.inc();
        }
        self.metrics.reports.inc();

        let num_relays = self.relay_map.len();
        #[cfg(wasm_browser)]
        let if_state = IfStateDetails::default();
        #[cfg(not(wasm_browser))]
        let if_state = IfStateDetails {
            have_v4: if_state.have_v4,
            have_v6: if_state.have_v6,
        };

        let mut report = Report::default();
        #[cfg(not(wasm_browser))]
        if let Some((addr_v4, varies_v4)) = pre_observed.v4 {
            report.udp_v4 = true;
            report.global_v4 = Some(addr_v4);
            if varies_v4.is_some() {
                report.mapping_varies_by_dest_ipv4 = varies_v4;
            }
        }
        #[cfg(not(wasm_browser))]
        if let Some((addr_v6, varies_v6)) = pre_observed.v6 {
            report.udp_v6 = true;
            report.global_v6 = Some(addr_v6);
            if varies_v6.is_some() {
                report.mapping_varies_by_dest_ipv6 = varies_v6;
            }
        }
        #[cfg(not(wasm_browser))]
        let qad_if_state = IfStateDetails {
            have_v4: if_state.have_v4 && pre_observed.v4.is_none(),
            have_v6: if_state.have_v6 && pre_observed.v6.is_none(),
        };
        #[cfg(wasm_browser)]
        let qad_if_state = if_state.clone();
        #[cfg(not(wasm_browser))]
        if num_relays == 0 && (report.global_v4.is_some() || report.global_v6.is_some()) {
            self.reports.last = Some(report.clone());
            return report;
        }

        // Start the reportgen client to start any needed probes
        let (actor, mut probe_rx) = reportgen::Client::new(
            self.reports.last.clone(),
            self.relay_map.clone(),
            self.probes.clone(),
            self.captive_portal_check,
            if_state.clone(),
            shutdown_token.child_token(),
            #[cfg(not(wasm_browser))]
            self.socket_state.clone(),
            #[cfg(not(wasm_browser))]
            self.tls_config.clone(),
        );

        #[cfg(not(wasm_browser))]
        let reports = {
            let reports_state = &self.reports;
            let relay_policy = &self.relay_resource_policy;
            qad_round::run(
                &mut self.qad_conns,
                &self.socket_state,
                &self.relay_map,
                &self.probes,
                &qad_if_state,
                do_full,
                &shutdown_token.child_token(),
                |partial_probes| {
                    let mut preview = Report::default();
                    if let Some((addr_v4, varies_v4)) = pre_observed.v4 {
                        preview.udp_v4 = true;
                        preview.global_v4 = Some(addr_v4);
                        if varies_v4.is_some() {
                            preview.mapping_varies_by_dest_ipv4 = varies_v4;
                        }
                    }
                    if let Some((addr_v6, varies_v6)) = pre_observed.v6 {
                        preview.udp_v6 = true;
                        preview.global_v6 = Some(addr_v6);
                        if varies_v6.is_some() {
                            preview.mapping_varies_by_dest_ipv6 = varies_v6;
                        }
                    }
                    for r in partial_probes {
                        preview.update(r);
                    }
                    preview_preferred_relay(reports_state, relay_policy, &mut preview);
                    on_partial(preview);
                },
            )
            .await
        };

        #[cfg(not(wasm_browser))]
        for r in reports {
            report.update(&r);
        }

        if self.have_enough_reports(&qad_if_state, do_full, num_relays, &report) {
            // check if we already have enough probes immediately after QAD returns
            trace!("have enough probe reports, aborting further probes");
            // shuts down the probes
            drop(actor);
        } else {
            #[cfg(not(wasm_browser))]
            let mut qad_v4_stream = self.qad_conns.watch_v4();
            #[cfg(wasm_browser)]
            let mut qad_v4_stream = n0_future::stream::empty::<Option<()>>();
            #[cfg(not(wasm_browser))]
            let mut qad_v6_stream = self.qad_conns.watch_v6();
            #[cfg(wasm_browser)]
            let mut qad_v6_stream = n0_future::stream::empty::<Option<()>>();

            loop {
                tokio::select! {
                    biased;

                    Some(Some(r)) = qad_v4_stream.next() => {
                        #[cfg(not(wasm_browser))]
                        {
                            trace!(?r, "new report from QAD V4");
                            report.update(&ProbeReport::QadIpv4(r));
                        }
                    }

                    Some(Some(r)) = qad_v6_stream.next() => {
                        #[cfg(not(wasm_browser))]
                        {
                            trace!(?r, "new report from QAD V6");
                            report.update(&ProbeReport::QadIpv6(r));
                        }
                    }

                    maybe_probe = probe_rx.recv() => {
                        let Some(probe_res) = maybe_probe else {
                            break;
                        };
                        match probe_res {
                            ProbeFinished::Regular(probe) => match probe {
                                Ok(probe) => {
                                    report.update(&probe);
                                    if self.have_enough_reports(&qad_if_state, do_full, num_relays, &report) {
                                        trace!("have enough probe reports, aborting further probes");
                                        // shuts down the probes
                                        drop(actor);
                                        break;
                                    }
                                }
                                Err(err) => {
                                    trace!("probe failed: {:?}", err);
                                }
                            },
                            #[cfg(not(wasm_browser))]
                            ProbeFinished::CaptivePortal(portal) => {
                                report.captive_portal = portal;
                            }
                        }
                    }
                }
            }
        }
        self.add_report_history_and_set_preferred_relay(&mut report);
        debug!(
            ?report,
            duration = ?now.elapsed(),
            "net_report generated",
        );

        report
    }

    #[cfg(all(not(wasm_browser), test))]
    async fn spawn_qad_probes(
        &mut self,
        if_state: &IfStateDetails,
        do_full: bool,
        shutdown_token: CancellationToken,
    ) -> Vec<ProbeReport> {
        qad_round::run(
            &mut self.qad_conns,
            &self.socket_state,
            &self.relay_map,
            &self.probes,
            if_state,
            do_full,
            &shutdown_token,
            |_| {},
        )
        .await
    }

    /// Check if we have enough information to consider the current report "good enough".
    fn have_enough_reports(
        &self,
        state: &IfStateDetails,
        do_full: bool,
        num_relays: usize,
        report: &Report,
    ) -> bool {
        #[cfg_attr(wasm_browser, allow(unused_mut))]
        let mut num_ipv4 = 0;
        #[cfg_attr(wasm_browser, allow(unused_mut))]
        let mut num_ipv6 = 0;
        let mut num_https = 0;
        for (typ, _, _) in report.relay_latency.iter() {
            match typ {
                #[cfg(not(wasm_browser))]
                Probe::QadIpv4 => {
                    num_ipv4 += 1;
                }
                #[cfg(not(wasm_browser))]
                Probe::QadIpv6 => {
                    num_ipv6 += 1;
                }
                Probe::Https => {
                    num_https += 1;
                }
            }
        }

        if do_full {
            // Full report, require more probes
            match (state.have_v4, state.have_v6) {
                (true, true) => {
                    // Both IPv4 and IPv6 are expected to be available
                    if num_ipv4 >= 2 && num_ipv6 >= 1 || num_ipv6 >= 2 && num_ipv4 >= 1 {
                        return true;
                    }
                }
                (true, false) => {
                    // Just Ipv4 is expected
                    if num_ipv4 >= 2 {
                        return true;
                    }
                }
                (false, true) => {
                    // Just Ipv6 is expected
                    if num_ipv6 >= 2 {
                        return true;
                    }
                }
                (false, false) => {}
            }
            if num_https >= num_relays {
                // If we have at least one https probe per relay, we are happy
                return true;
            }
            false
        } else {
            // Incremental reports, here the requirements are reduced further
            match (state.have_v4, state.have_v6) {
                (true, true) => {
                    // Both IPv4 and IPv6 are expected to be available
                    if num_ipv4 >= 1 && num_ipv6 >= 1 {
                        return true;
                    }
                }
                (true, false) => {
                    // Just Ipv4 is expected
                    if num_ipv4 >= 1 {
                        return true;
                    }
                }
                (false, true) => {
                    // Just Ipv6 is expected
                    if num_ipv6 >= 1 {
                        return true;
                    }
                }
                (false, false) => {}
            }
            if num_https >= num_relays {
                // If we have at least one https probe per relay, we are happy
                return true;
            }
            false
        }
    }

    /// Adds `r` to the set of recent Reports and mutates `r.preferred_relay` to contain the best recent one.
    fn add_report_history_and_set_preferred_relay(&mut self, r: &mut Report) {
        let mut prev_relay = None;
        if let Some(ref last) = self.reports.last {
            prev_relay.clone_from(&last.preferred_relay);

            // If we don't have new information, copy this from the last report
            if r.mapping_varies_by_dest_ipv4.is_none() {
                r.mapping_varies_by_dest_ipv4 = last.mapping_varies_by_dest_ipv4;
            }
            if r.mapping_varies_by_dest_ipv6.is_none() {
                r.mapping_varies_by_dest_ipv6 = last.mapping_varies_by_dest_ipv6;
            }
        }

        let now = Instant::now();
        const MAX_AGE: Duration = Duration::from_secs(5 * 60);

        // relay ID => its best recent latency in last MAX_AGE
        let mut best_recent = RelayLatencies::default();

        // chain the current report as we are still mutating it
        let prevs_iter = self
            .reports
            .prev
            .iter()
            .map(|(a, b)| -> (&Instant, &Report) { (a, b) });

        let mut to_remove = Vec::new();
        for (t, pr) in prevs_iter {
            if now.duration_since(*t) > MAX_AGE {
                to_remove.push(*t);
                continue;
            }
            best_recent.merge(&pr.relay_latency);
        }
        // merge in current run
        best_recent.merge(&r.relay_latency);

        for t in to_remove {
            self.reports.prev.remove(&t);
        }

        // Pick the currently-alive relay with the highest signaling priority
        // group first, breaking ties within the same group by best recent RTT
        // (with 2/3 latency hysteresis when staying inside the same group).
        select_preferred_relay(
            &self.relay_resource_policy,
            prev_relay.as_ref(),
            &best_recent,
            r,
        );

        self.reports.prev.insert(now, r.clone());
        self.reports.last = Some(r.clone());
    }
}

fn relay_allowed_for_home(
    policy: &crate::endpoint::RelayResourcePolicy,
    url: &RelayUrl,
) -> bool {
    policy.allows(url, crate::endpoint::RelayResourceUse::DataRelay)
        || policy.allows(url, crate::endpoint::RelayResourceUse::Signaling)
}

fn select_preferred_relay(
    policy: &crate::endpoint::RelayResourcePolicy,
    prev_relay: Option<&RelayUrl>,
    best_recent: &RelayLatencies,
    r: &mut Report,
) {
    let mut best_group = usize::MAX;
    let mut best_any = Duration::default();
    let mut old_relay_cur_latency = Duration::default();
    let mut old_relay_group = usize::MAX;
    let mut old_relay_eligible = false;

    for (_, url, duration) in r.relay_latency.iter() {
        if !relay_allowed_for_home(policy, url) {
            continue;
        }
        let group = policy.signaling_priority(url).unwrap_or(usize::MAX);
        if prev_relay == Some(url) {
            old_relay_cur_latency = duration;
            old_relay_group = group;
            old_relay_eligible = true;
        }
        if let Some(best) = best_recent.get(url)
            && (r.preferred_relay.is_none()
                || group < best_group
                || (group == best_group && best < best_any))
        {
            best_group = group;
            best_any = best;
            r.preferred_relay.replace(url.clone());
        }
    }

    // Within the same priority group, keep the previous home relay if it is
    // still accessible and the newcomer is not meaningfully faster (> 33%).
    // Across distinct signaling groups, the higher-priority group always wins
    // (failover flapping is bounded by RelayActor's cooldown).
    if let Some(prev) = prev_relay
        && old_relay_eligible
        && r.preferred_relay.as_ref() != Some(prev)
        && best_group == old_relay_group
        && !old_relay_cur_latency.is_zero()
        && best_any > old_relay_cur_latency / 3 * 2
    {
        r.preferred_relay = Some(prev.clone());
    }
}

/// Computes `preferred_relay` for a progressive partial report without mutating
/// [`Reports`] history.
#[cfg(not(wasm_browser))]
fn preview_preferred_relay(
    reports: &Reports,
    policy: &crate::endpoint::RelayResourcePolicy,
    r: &mut Report,
) {
    let prev_relay = reports.last.as_ref().and_then(|last| last.preferred_relay.clone());
    let now = Instant::now();
    const MAX_AGE: Duration = Duration::from_secs(5 * 60);

    let mut best_recent = RelayLatencies::default();
    for (t, pr) in &reports.prev {
        if now.duration_since(*t) <= MAX_AGE {
            best_recent.merge(&pr.relay_latency);
        }
    }
    best_recent.merge(&r.relay_latency);

    select_preferred_relay(policy, prev_relay.as_ref(), &best_recent, r);
}

/// Deduplication key for remote observation targets.
///
/// Non-loopback destinations deduplicate by canonical remote `IpAddr` so two
/// Anycast IPs of a single observer domain count as two independent targets,
/// while repeated probes to the same remote IP (even on different ports) never
/// double-count. Loopback addresses retain `(IpAddr, port)` granularity so
/// local test harnesses hosting multiple mock observers on `127.0.0.1` ports
/// remain distinct while exact aliases (`localhost:P` vs `127.0.0.1:P`) still
/// deduplicate.
#[cfg(not(wasm_browser))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ObservationDestKey {
    Ip(std::net::IpAddr),
    Loopback(SocketAddr),
}

#[cfg(not(wasm_browser))]
impl ObservationDestKey {
    pub(crate) fn from_addr(addr: SocketAddr) -> Self {
        let ip = addr.ip().to_canonical();
        if ip.is_loopback() {
            Self::Loopback(SocketAddr::new(ip, addr.port()))
        } else {
            Self::Ip(ip)
        }
    }
}

/// One physical-observation budget, shared by QAD and STUN before submission.
#[cfg(not(wasm_browser))]
pub(crate) struct ObservationDestinations {
    limit: usize,
    destinations: std::sync::Mutex<std::collections::HashSet<ObservationDestKey>>,
}

#[cfg(not(wasm_browser))]
impl ObservationDestinations {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            destinations: Default::default(),
        }
    }

    pub(crate) fn admit(&self, destination: SocketAddr) -> bool {
        let mut destinations = self
            .destinations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let key = ObservationDestKey::from_addr(destination);
        destinations.len() < self.limit && destinations.insert(key)
    }
}

#[cfg(not(wasm_browser))]
pub(crate) async fn resolve_mapping_observers(
    relay: Arc<RelayConfig>,
    dns: &DnsResolver,
    family: iroh_relay::ObservationFamily,
) -> std::io::Result<Vec<(Arc<RelayConfig>, SocketAddr)>> {
    let destinations: Vec<SocketAddr> = match family {
        iroh_relay::ObservationFamily::Ipv4 => reportgen::get_relay_addrs_ipv4(dns, &relay)
            .await
            .map(|addrs| addrs.into_iter().map(SocketAddr::V4).collect()),
        iroh_relay::ObservationFamily::Ipv6 => reportgen::get_relay_addrs_ipv6(dns, &relay)
            .await
            .map(|addrs| addrs.into_iter().map(SocketAddr::V6).collect()),
    }
    .map_err(std::io::Error::other)?;
    let mut resolved = Vec::with_capacity(destinations.len());
    let mut saw_excluded = false;
    for destination in destinations {
        if netwatch::interfaces::is_excluded_virtual_ip(destination.ip()) {
            saw_excluded = true;
            continue;
        }
        let mut pinned = (*relay).clone();
        if let Some(quic) = &mut pinned.quic {
            match destination.ip() {
                std::net::IpAddr::V4(ip) => quic.dial_addresses.ipv4 = Some(ip),
                std::net::IpAddr::V6(ip) => quic.dial_addresses.ipv6 = Some(ip),
            }
        }
        resolved.push((Arc::new(pinned), destination));
    }
    if resolved.is_empty() {
        return Err(if saw_excluded {
            std::io::ErrorKind::PermissionDenied.into()
        } else {
            std::io::Error::other("observer has no usable address for family")
        });
    }
    Ok(resolved)
}

#[cfg(not(wasm_browser))]
async fn resolve_mapping_observer(
    relay: Arc<RelayConfig>,
    dns: &DnsResolver,
    family: iroh_relay::ObservationFamily,
) -> std::io::Result<(Arc<RelayConfig>, SocketAddr)> {
    resolve_mapping_observers(relay, dns, family)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| std::io::Error::other("observer has no usable address for family"))
}

/// A single, ordered QAD result from the same noq endpoint as application QUIC.
#[cfg(not(wasm_browser))]
pub(crate) struct MappingProbeSample {
    pub observer: String,
    pub destination: SocketAddr,
    pub mapped: SocketAddr,
    pub observed_at: Instant,
}

#[cfg(not(wasm_browser))]
pub(crate) async fn observe_mapping_sample_resolved(
    relay: Arc<RelayConfig>,
    destination: SocketAddr,
    client: QuicClient,
    dns: DnsResolver,
    cancel: CancellationToken,
    qad: Option<&QadSubmission>,
    family: iroh_relay::ObservationFamily,
    destinations: Option<&ObservationDestinations>,
) -> std::io::Result<MappingProbeSample> {
    if destinations.is_some_and(|destinations| !destinations.admit(destination)) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "duplicate or over-budget observation destination",
        ));
    }
    let observer = relay.url.to_string();
    let (report, conn) = time::timeout(QAD_PROBE_TIMEOUT, async {
        match family {
            iroh_relay::ObservationFamily::Ipv4 => {
                run_probe_v4(relay, client, dns, cancel, qad).await
            }
            iroh_relay::ObservationFamily::Ipv6 => {
                run_probe_v6(relay, client, dns, cancel, qad).await
            }
        }
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "QAD timed out"))?
    .map_err(|error| std::io::Error::other(format!("QAD mapping observation: {error:#}")))?;
    conn.conn
        .close(QUIC_ADDR_DISC_CLOSE_CODE, QUIC_ADDR_DISC_CLOSE_REASON);
    Ok(MappingProbeSample {
        observer,
        destination: report.destination,
        mapped: report.addr,
        observed_at: Instant::now(),
    })
}

#[cfg(not(wasm_browser))]
pub(crate) async fn observe_mapping_sample(
    relay: Arc<RelayConfig>,
    client: QuicClient,
    dns: DnsResolver,
    cancel: CancellationToken,
    qad: Option<&QadSubmission>,
    family: iroh_relay::ObservationFamily,
    destinations: Option<&ObservationDestinations>,
) -> std::io::Result<MappingProbeSample> {
    let (relay, destination) = resolve_mapping_observer(relay, &dns, family).await?;
    observe_mapping_sample_resolved(
        relay,
        destination,
        client,
        dns,
        cancel,
        qad,
        family,
        destinations,
    )
    .await
}

/// Run one observer at a time. Net report's parallel results and aggregate
/// `mapping_varies_by_dest` cannot establish port allocation order.
#[cfg(not(wasm_browser))]
pub(crate) async fn observe_mapping_sequence(
    servers: &RelayMap,
    client: QuicClient,
    dns_resolver: DnsResolver,
    cancel: CancellationToken,
    qad: Option<&QadSubmission>,
) -> std::io::Result<Vec<MappingProbeSample>> {
    use std::io;

    let relays = servers.relays::<Vec<_>>();
    if relays.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "at least two configured QAD observers required",
        ));
    }
    let mut results: Vec<MappingProbeSample> = Vec::with_capacity(relays.len().max(2));
    let mut last_error = None;
    for relay in relays {
        let resolved_targets = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(io::Error::new(
                io::ErrorKind::Interrupted, "mapping observation cancelled",
            )),
            resolved = time::timeout(
                QAD_PROBE_TIMEOUT,
                resolve_mapping_observers(relay.clone(), &dns_resolver, iroh_relay::ObservationFamily::Ipv4),
            ) => match resolved {
                Ok(Ok(targets)) => targets,
                Ok(Err(error)) => {
                    last_error = Some(error);
                    continue;
                }
                Err(_) => {
                    last_error = Some(io::Error::new(io::ErrorKind::TimedOut, "mapping observation timed out"));
                    continue;
                }
            },
        };
        for (pinned_relay, _dest) in resolved_targets {
            let started = Instant::now();
            let probe = time::timeout(
                QAD_PROBE_TIMEOUT,
                run_probe_v4(
                    pinned_relay.clone(),
                    client.clone(),
                    dns_resolver.clone(),
                    cancel.child_token(),
                    qad,
                ),
            );
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(io::Error::new(
                    io::ErrorKind::Interrupted, "mapping observation cancelled",
                )),
                result = probe => result
                    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "mapping observation timed out"))
                    .and_then(|result| result.map_err(|error| io::Error::other(format!("QAD mapping observation: {error:#}")))),
            };
            match result {
                Ok((report, conn)) => {
                    event!(
                        target: "iroh::_events::qad::ordered_observation",
                        Level::DEBUG,
                        observer = %pinned_relay.url,
                        destination = %report.destination,
                        outcome = "succeeded",
                        elapsed_ms = started.elapsed().as_millis(),
                    );
                    // Aliases or multiple ports on one remote IP are not independent mapping evidence.
                    let key = ObservationDestKey::from_addr(report.destination);
                    if !results
                        .iter()
                        .any(|sample| ObservationDestKey::from_addr(sample.destination) == key)
                    {
                        results.push(MappingProbeSample {
                            observer: pinned_relay.url.to_string(),
                            destination: report.destination,
                            mapped: report.addr,
                            observed_at: Instant::now(),
                        });
                    }
                    conn.conn
                        .close(QUIC_ADDR_DISC_CLOSE_CODE, QUIC_ADDR_DISC_CLOSE_REASON);
                }
                Err(error) => {
                    event!(
                        target: "iroh::_events::qad::ordered_observation",
                        Level::DEBUG,
                        observer = %pinned_relay.url,
                        outcome = "skipped",
                        error_kind = ?error.kind(),
                        elapsed_ms = started.elapsed().as_millis(),
                    );
                    last_error = Some(error);
                }
            }
        }
    }
    if results.len() < 2 {
        return Err(last_error.unwrap_or_else(|| {
            io::Error::other("at least two independent QAD destinations required")
        }));
    }
    Ok(results)
}

#[cfg(not(wasm_browser))]
async fn run_probe_v4(
    relay: Arc<RelayConfig>,
    quic_client: QuicClient,
    dns_resolver: DnsResolver,
    shutdown_token: CancellationToken,
    qad: Option<&QadSubmission>,
) -> n0_error::Result<(QadProbeReport, QadConn), QadProbeError> {
    use noq_proto::PathId;

    let relay_addr = reportgen::get_relay_addr_ipv4(&dns_resolver, &relay)
        .await
        .map_err(|source| e!(QadProbeError::GetRelayAddr { source }))?;

    if netwatch::interfaces::is_excluded_virtual_ip((*relay_addr.ip()).into()) {
        return Err(e!(QadProbeError::ExcludedAddress));
    }
    trace!(?relay_addr, "resolved relay server address");
    let host = relay_tls_server_name(&relay).ok_or_else(|| e!(QadProbeError::MissingHost))?;
    let started = Instant::now();
    let context: &(dyn std::any::Any + Sync) = qad.map_or(&(), |qad| qad);
    let conn = quic_client
        .create_conn_with_sender_context(relay_addr.into(), &host, context)
        .await
        .map_err(|source| e!(QadProbeError::Quic { source }))?;

    let mut watcher = conn.observed_external_addr();

    // wait for an addr
    let addr = watcher
        .next()
        .await
        .ok_or_else(|| e!(QadProbeError::ReceiverDropped))?;
    iroh_relay::client::relay_diagnostic(format_args!(
        "qad-address-received host={host} destination={relay_addr} elapsed_ms={}",
        started.elapsed().as_millis()
    ));
    let report = QadProbeReport {
        relay: relay.url.clone(),
        addr: SocketAddr::new(addr.ip().to_canonical(), addr.port()),
        destination: relay_addr.into(),
        latency: conn.rtt(PathId::ZERO).unwrap_or_default(),
    };

    let observer = Watchable::new(None);
    let endpoint = relay.url.clone();
    let handle = task::spawn(shutdown_token.run_until_cancelled_owned({
        let conn = conn.clone();
        let observer = observer.clone();
        async move {
            while let Some(val) = watcher.next().await {
                // if we've sent to an ipv4 address, but received an observed address
                // that is ivp6 then the address is an [IPv4-Mapped IPv6 Addresses](https://doc.rust-lang.org/beta/std/net/struct.Ipv6Addr.html#ipv4-mapped-ipv6-addresses)
                let val = SocketAddr::new(val.ip().to_canonical(), val.port());
                let latency = conn.rtt(PathId::ZERO).unwrap_or_default();
                observer
                    .set(Some(QadProbeReport {
                        relay: endpoint.clone(),
                        addr: val,
                        destination: relay_addr.into(),
                        latency,
                    }))
                    .ok();
            }
        }
    }));
    let handle = AbortOnDropHandle::new(handle);

    Ok((
        report,
        QadConn {
            conn,
            observer,
            _handle: handle,
        },
    ))
}

#[cfg(not(wasm_browser))]
async fn run_probe_v6(
    relay: Arc<RelayConfig>,
    quic_client: QuicClient,
    dns_resolver: DnsResolver,
    shutdown_token: CancellationToken,
    qad: Option<&QadSubmission>,
) -> n0_error::Result<(QadProbeReport, QadConn), QadProbeError> {
    use noq_proto::PathId;

    let relay_addr = reportgen::get_relay_addr_ipv6(&dns_resolver, &relay)
        .await
        .map_err(|source| e!(QadProbeError::GetRelayAddr { source }))?;

    if netwatch::interfaces::is_excluded_virtual_ip((*relay_addr.ip()).into()) {
        return Err(e!(QadProbeError::ExcludedAddress));
    }
    if let Err(err) = crate::socket::binding_scope::BindingScope::route_binding(
        SocketAddr::new(std::net::IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), 0),
        relay_addr.into(),
    ) && err.kind() == std::io::ErrorKind::NetworkUnreachable
    {
        return Err(e!(QadProbeError::ExcludedAddress));
    }
    trace!(?relay_addr, "resolved relay server address");
    let host = relay_tls_server_name(&relay).ok_or_else(|| e!(QadProbeError::MissingHost))?;
    let context: &(dyn std::any::Any + Sync) = qad.map_or(&(), |qad| qad);
    let conn = quic_client
        .create_conn_with_sender_context(relay_addr.into(), &host, context)
        .await
        .map_err(|source| e!(QadProbeError::Quic { source }))?;

    let mut watcher = conn.observed_external_addr();

    // wait for an addr
    let addr = watcher
        .next()
        .await
        .ok_or_else(|| e!(QadProbeError::ReceiverDropped))?;
    let report = QadProbeReport {
        relay: relay.url.clone(),
        addr: SocketAddr::new(addr.ip().to_canonical(), addr.port()),
        destination: relay_addr.into(),
        latency: conn.rtt(PathId::ZERO).unwrap_or_default(),
    };

    let observer = Watchable::new(None);
    let endpoint = relay.url.clone();
    let handle = task::spawn(shutdown_token.run_until_cancelled_owned({
        let observer = observer.clone();
        let conn = conn.clone();
        async move {
            while let Some(val) = watcher.next().await {
                // if we've sent to an ipv4 address, but received an observed address
                // that is ivp6 then the address is an [IPv4-Mapped IPv6 Addresses](https://doc.rust-lang.org/beta/std/net/struct.Ipv6Addr.html#ipv4-mapped-ipv6-addresses)
                let val = SocketAddr::new(val.ip().to_canonical(), val.port());
                let latency = conn.rtt(PathId::ZERO).unwrap_or_default();
                observer
                    .set(Some(QadProbeReport {
                        relay: endpoint.clone(),
                        addr: val,
                        destination: relay_addr.into(),
                        latency,
                    }))
                    .ok();
            }
        }
    }));
    let handle = AbortOnDropHandle::new(handle);

    Ok((
        report,
        QadConn {
            conn,
            observer,
            _handle: handle,
        },
    ))
}

#[cfg(not(wasm_browser))]
fn relay_tls_server_name(relay: &RelayConfig) -> Option<std::borrow::Cow<'_, str>> {
    // host_str() includes brackets around IPv6 literals.
    match relay.url.host()? {
        url::Host::Domain(name) => Some(name.into()),
        url::Host::Ipv4(ip) => Some(ip.to_string().into()),
        url::Host::Ipv6(ip) => Some(ip.to_string().into()),
    }
}

#[cfg(test)]
mod test_utils {
    //! Creates a relay server against which to perform tests

    use iroh_relay::{RelayConfig, RelayQuicConfig, server};

    pub(crate) async fn relay() -> (server::Server, RelayConfig) {
        let server = server::Server::spawn(server::testing::server_config())
            .await
            .expect("should serve relay");
        let quic = Some(RelayQuicConfig::new(
            server.quic_addr().expect("server should run quic").port(),
        ));
        let endpoint_desc =
            RelayConfig::new(server.https_url().expect("should work as relay"), quic);

        (server, endpoint_desc)
    }

    /// Create a [`crate::RelayMap`] of the given size.
    ///
    /// This function uses [`relay`]. Note that the returned map uses internal order that will
    /// often _not_ match the order of the servers.
    pub(crate) async fn relay_map(relays: usize) -> (Vec<server::Server>, crate::RelayMap) {
        let mut servers = Vec::with_capacity(relays);
        let mut endpoints = Vec::with_capacity(relays);
        for _ in 0..relays {
            let (relay_server, endpoint) = relay().await;
            servers.push(relay_server);
            endpoints.push(endpoint);
        }
        (servers, crate::RelayMap::from_iter(endpoints))
    }
}

#[cfg(all(test, with_crypto_provider))]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};

    use iroh_base::RelayUrl;
    use iroh_dns::dns::DnsResolver;
    use iroh_relay::tls::{CaTlsConfig, default_provider};
    use n0_error::{Result, StdResultExt};
    use n0_tracing_test::traced_test;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::net_report::probes::Probe;

    #[cfg(not(wasm_browser))]
    #[test]
    fn observation_destinations_deduplicate_by_remote_ip() {
        let budget = ObservationDestinations::new(4);
        // Two distinct Anycast IPs of one domain both admit.
        assert!(budget.admit("104.21.40.101:443".parse().unwrap()));
        assert!(budget.admit("172.67.184.88:443".parse().unwrap()));
        // Repeated probe to the same remote IP on another port is rejected.
        assert!(!budget.admit("104.21.40.101:3478".parse().unwrap()));
        assert!(!budget.admit("172.67.184.88:7842".parse().unwrap()));
        // Loopback aliases collapse while distinct loopback IPs or ports remain distinct.
        assert!(budget.admit("127.0.0.1:4430".parse().unwrap()));
        assert!(!budget.admit("127.0.0.1:4430".parse().unwrap()));
        assert!(budget.admit("127.0.0.2:4430".parse().unwrap()));
    }

    #[test]
    fn relay_tls_server_names() {
        for (url, expected) in [
            ("https://relay.example.test", "relay.example.test"),
            ("https://192.0.2.10", "192.0.2.10"),
            ("https://[2001:db8::10]", "2001:db8::10"),
        ] {
            let relay = RelayConfig::from(url.parse::<RelayUrl>().unwrap());
            assert_eq!(relay_tls_server_name(&relay).as_deref(), Some(expected));
        }
    }

    #[tokio::test]
    async fn qad_probe_accepts_ipv6_literal_relay_url() {
        use std::net::Ipv6Addr;

        use iroh_relay::{RelayQuicConfig, server};

        match std::net::UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)) {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AddrNotAvailable => {
                eprintln!("skipping IPv6 QAD probe: IPv6 loopback is unavailable ({err})");
                return;
            }
            Err(err) => panic!("failed to bind IPv6 loopback: {err}"),
        }

        let (certs, server_crypto) = server::testing::self_signed_tls_certs_and_config();
        let mut roots = rustls::RootCertStore::empty();
        for cert in certs {
            roots.add(cert).unwrap();
        }
        let client_crypto = rustls::ClientConfig::builder_with_provider(default_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let mut config = server::testing::server_config();
        config.relay = None;
        let quic = config.quic.as_mut().unwrap();
        // Dual-stack sockets cannot bind to ::1 on Windows.
        quic.bind_addr = (Ipv6Addr::UNSPECIFIED, 0).into();
        quic.server_config = Some(server_crypto);
        let server = server::Server::spawn(config).await.unwrap();
        let server_addr =
            SocketAddr::from((Ipv6Addr::LOCALHOST, server.quic_addr().unwrap().port()));
        let ep = noq::Endpoint::client((Ipv6Addr::UNSPECIFIED, 0).into()).unwrap();
        let client_addr = SocketAddr::from((Ipv6Addr::LOCALHOST, ep.local_addr().unwrap().port()));
        let client = QuicClient::new(ep.clone(), client_crypto);
        let shutdown = CancellationToken::new();
        let https_port = if server_addr.port() == 443 { 8443 } else { 443 };
        let relay = RelayConfig::new(
            format!("https://[::1]:{https_port}").parse().unwrap(),
            Some(RelayQuicConfig::new(server_addr.port())),
        );

        let result = time::timeout(Duration::from_secs(5), async {
            // Verify the same server accepts the bare IPv6 address.
            let control = client
                .create_conn(server_addr, "::1")
                .await
                .map_err(|err| format!("control connection failed: {err:#}"))?;
            let observed = control
                .observed_external_addr()
                .next()
                .await
                .ok_or_else(|| "control connection returned no address".to_owned())?;
            control.close(0u32.into(), b"control complete");

            let (report, conn) = run_probe_v6(
                Arc::new(relay),
                client,
                DnsResolver::new(),
                shutdown.clone(),
                None,
            )
            .await
            .map_err(|err| format!("IPv6 literal QAD probe failed: {err:#}"))?;
            Ok::<_, String>((observed, report, conn))
        })
        .await;

        shutdown.cancel();
        ep.close(0u32.into(), b"test complete");
        let (_, server_result) = time::timeout(Duration::from_secs(5), async {
            tokio::join!(ep.wait_idle(), server.shutdown())
        })
        .await
        .expect("QAD test cleanup timed out");
        server_result.unwrap();

        let (observed, report, _conn) = result
            .expect("IPv6 QAD probe timed out")
            .unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(observed, client_addr);
        assert_eq!(report.addr, client_addr);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[traced_test]
    async fn test_basic() -> Result<()> {
        let (server, relay) = test_utils::relay().await;
        let client_config = iroh_relay::tls::make_dangerous_client_config();
        let ep = noq::Endpoint::client(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0)).anyerr()?;
        let quic_addr_disc = QuicConfig {
            client: QuicClient::new(ep.clone(), client_config),
            ipv4: true,
            ipv6: true,
        };
        let relay_map = RelayMap::from(relay);

        let resolver = DnsResolver::new();
        let tls_config = CaTlsConfig::insecure_skip_verify()
            .client_config(default_provider())
            .expect("infallible");
        let opts = Options::new(tls_config).quic_config(Some(quic_addr_disc.clone()));
        let mut client = Client::new(
            resolver.clone(),
            relay_map.clone(),
            opts.clone(),
            Default::default(),
        );
        let if_state = IfStateDetails::fake();

        // Note that the ProbePlan will change with each iteration.
        for i in 0..5 {
            let cancel = CancellationToken::new();
            println!("--round {i}");
            let r = client
                .get_report(if_state.clone(), false, cancel.child_token())
                .await;

            assert!(r.has_udp(), "want UDP");
            dbg!(&r);
            assert!(
                !r.relay_latency.is_empty(),
                "expected at least 1 key in RelayLatency; got none",
            );
            assert!(
                r.relay_latency.iter().next().is_some(),
                "expected key 1 in RelayLatency; got {:?}",
                r.relay_latency
            );
            assert!(r.global_v4.is_some(), "expected globalV4 set");
            assert!(r.preferred_relay.is_some(),);
            cancel.cancel();
        }

        drop(client);
        ep.wait_idle().await;
        server.shutdown().await?;

        Ok(())
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn test_add_report_history_set_preferred_relay() -> Result {
        fn relay_url(i: u16) -> RelayUrl {
            format!("http://{i}.com").parse().unwrap()
        }

        // report returns a *Report from (relay host, Duration)+ pairs.
        fn report(a: impl IntoIterator<Item = (&'static str, u64)>) -> Option<Report> {
            let mut report = Report::default();
            for (s, d) in a {
                assert!(s.starts_with('d'), "invalid relay server key");
                let id: u16 = s[1..].parse().unwrap();
                report.relay_latency.update_relay(
                    relay_url(id),
                    Duration::from_secs(d),
                    Probe::QadIpv4,
                );
            }

            Some(report)
        }
        struct Step {
            /// Delay in seconds
            after: u64,
            r: Option<Report>,
        }
        struct Test {
            name: &'static str,
            steps: Vec<Step>,
            /// want PreferredRelay on final step
            want_relay: Option<RelayUrl>,
            // wanted len(c.prev)
            want_prev_len: usize,
        }

        let tests = [
            Test {
                name: "first_reading",
                steps: vec![Step {
                    after: 0,
                    r: report([("d1", 2), ("d2", 3)]),
                }],
                want_prev_len: 1,
                want_relay: Some(relay_url(1)),
            },
            Test {
                name: "with_two",
                steps: vec![
                    Step {
                        after: 0,
                        r: report([("d1", 2), ("d2", 3)]),
                    },
                    Step {
                        after: 1,
                        r: report([("d1", 4), ("d2", 3)]),
                    },
                ],
                want_prev_len: 2,
                want_relay: Some(relay_url(1)), // t0's d1 of 2 is still best
            },
            Test {
                name: "but_now_d1_gone",
                steps: vec![
                    Step {
                        after: 0,
                        r: report([("d1", 2), ("d2", 3)]),
                    },
                    Step {
                        after: 1,
                        r: report([("d1", 4), ("d2", 3)]),
                    },
                    Step {
                        after: 2,
                        r: report([("d2", 3)]),
                    },
                ],
                want_prev_len: 3,
                want_relay: Some(relay_url(2)), // only option
            },
            Test {
                name: "d1_is_back",
                steps: vec![
                    Step {
                        after: 0,
                        r: report([("d1", 2), ("d2", 3)]),
                    },
                    Step {
                        after: 1,
                        r: report([("d1", 4), ("d2", 3)]),
                    },
                    Step {
                        after: 2,
                        r: report([("d2", 3)]),
                    },
                    Step {
                        after: 3,
                        r: report([("d1", 4), ("d2", 3)]),
                    }, // same as 2 seconds ago
                ],
                want_prev_len: 4,
                want_relay: Some(relay_url(1)), // t0's d1 of 2 is still best
            },
            Test {
                name: "things_clean_up",
                steps: vec![
                    Step {
                        after: 0,
                        r: report([("d1", 1), ("d2", 2)]),
                    },
                    Step {
                        after: 1,
                        r: report([("d1", 1), ("d2", 2)]),
                    },
                    Step {
                        after: 2,
                        r: report([("d1", 1), ("d2", 2)]),
                    },
                    Step {
                        after: 3,
                        r: report([("d1", 1), ("d2", 2)]),
                    },
                    Step {
                        after: 10 * 60,
                        r: report([("d3", 3)]),
                    },
                ],
                want_prev_len: 1, // t=[0123]s all gone. (too old, older than 10 min)
                want_relay: Some(relay_url(3)), // only option
            },
            Test {
                name: "preferred_relay_hysteresis_no_switch",
                steps: vec![
                    Step {
                        after: 0,
                        r: report([("d1", 4), ("d2", 5)]),
                    },
                    Step {
                        after: 1,
                        r: report([("d1", 4), ("d2", 3)]),
                    },
                ],
                want_prev_len: 2,
                want_relay: Some(relay_url(1)), // 2 didn't get fast enough
            },
            Test {
                name: "preferred_relay_hysteresis_do_switch",
                steps: vec![
                    Step {
                        after: 0,
                        r: report([("d1", 4), ("d2", 5)]),
                    },
                    Step {
                        after: 1,
                        r: report([("d1", 4), ("d2", 1)]),
                    },
                ],
                want_prev_len: 2,
                want_relay: Some(relay_url(2)), // 2 got fast enough
            },
        ];
        let resolver = DnsResolver::new();
        let tls_config = CaTlsConfig::insecure_skip_verify()
            .client_config(default_provider())
            .expect("infallible");
        for mut tt in tests {
            println!("test: {}", tt.name);
            let relay_map = RelayMap::empty();
            let opts = Options::new(tls_config.clone());
            let mut client = Client::new(resolver.clone(), relay_map, opts, Default::default());
            for s in &mut tt.steps {
                // trigger the timer
                tokio::time::advance(Duration::from_secs(s.after)).await;
                client.add_report_history_and_set_preferred_relay(s.r.as_mut().unwrap());
            }
            let last_report = tt.steps.last().unwrap().r.clone().unwrap();
            let got = client.reports.prev.len();
            let want = tt.want_prev_len;
            assert_eq!(got, want, "prev length");
            let got = &last_report.preferred_relay;
            let want = &tt.want_relay;
            assert_eq!(got, want, "preferred_relay");
        }

        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn preferred_relay_respects_signaling_priority_groups_and_same_group_rtt() {
        let custom_high: RelayUrl = "https://custom-high.example.com".parse().unwrap();
        let official_a: RelayUrl = "https://aps1-1.relay.n0.iroh.link".parse().unwrap();
        let official_b: RelayUrl = "https://euc1-1.relay.n0.iroh.link".parse().unwrap();
        let disallowed: RelayUrl = "https://blocked.example.com".parse().unwrap();

        let ch = custom_high.clone();
        let oa = official_a.clone();
        let ob = official_b.clone();
        let policy = crate::endpoint::RelayResourcePolicy::new(move |url, usage| {
            matches!(
                usage,
                crate::endpoint::RelayResourceUse::Signaling
                    | crate::endpoint::RelayResourceUse::DataRelay
            ) && (url == &ch || url == &oa || url == &ob)
        })
        .with_signaling_priority({
            let ch = custom_high.clone();
            let oa = official_a.clone();
            let ob = official_b.clone();
            move |url| {
                if url == &ch {
                    Some(0)
                } else if url == &oa || url == &ob {
                    // Multi-region official pool shares one priority group.
                    Some(1)
                } else {
                    None
                }
            }
        });

        let resolver = DnsResolver::new();
        let tls_config = CaTlsConfig::insecure_skip_verify()
            .client_config(default_provider())
            .expect("infallible");
        let opts = Options::new(tls_config).relay_resource_policy(policy);
        let mut client = Client::new(resolver, RelayMap::empty(), opts, Default::default());

        // Step 1: slower higher-priority custom relay (120ms) strictly beats
        // faster lower-priority official pool (5ms) and disallowed relay (1ms).
        let mut r1 = Report::default();
        r1.relay_latency
            .update_relay(custom_high.clone(), Duration::from_millis(120), Probe::Https);
        r1.relay_latency
            .update_relay(official_a.clone(), Duration::from_millis(5), Probe::Https);
        r1.relay_latency
            .update_relay(official_b.clone(), Duration::from_millis(20), Probe::Https);
        r1.relay_latency
            .update_relay(disallowed.clone(), Duration::from_millis(1), Probe::Https);
        client.add_report_history_and_set_preferred_relay(&mut r1);
        assert_eq!(r1.preferred_relay, Some(custom_high.clone()));

        // Step 2: when custom_high disappears, official pool falls back and picks fastest RTT.
        tokio::time::advance(Duration::from_secs(1)).await;
        let mut r2 = Report::default();
        r2.relay_latency
            .update_relay(official_a.clone(), Duration::from_millis(30), Probe::Https);
        r2.relay_latency
            .update_relay(official_b.clone(), Duration::from_millis(25), Probe::Https);
        client.add_report_history_and_set_preferred_relay(&mut r2);
        // best_recent still remembers official_a at 5ms.
        assert_eq!(r2.preferred_relay, Some(official_a.clone()));

        // Step 3: within the same official group, marginal improvement stays sticky (2/3 hysteresis).
        tokio::time::advance(Duration::from_secs(6 * 60)).await;
        let mut r3 = Report::default();
        r3.relay_latency
            .update_relay(official_a.clone(), Duration::from_millis(30), Probe::Https);
        r3.relay_latency
            .update_relay(official_b.clone(), Duration::from_millis(25), Probe::Https);
        client.add_report_history_and_set_preferred_relay(&mut r3);
        assert_eq!(r3.preferred_relay, Some(official_a.clone()));

        // Step 4: significantly faster peer in the same group switches.
        tokio::time::advance(Duration::from_secs(1)).await;
        let mut r4 = Report::default();
        r4.relay_latency
            .update_relay(official_a.clone(), Duration::from_millis(30), Probe::Https);
        r4.relay_latency
            .update_relay(official_b.clone(), Duration::from_millis(10), Probe::Https);
        client.add_report_history_and_set_preferred_relay(&mut r4);
        assert_eq!(r4.preferred_relay, Some(official_b.clone()));

        // Step 5: higher-priority group returns -> immediately promotes regardless of RTT.
        tokio::time::advance(Duration::from_secs(1)).await;
        let mut r5 = Report::default();
        r5.relay_latency
            .update_relay(custom_high.clone(), Duration::from_millis(150), Probe::Https);
        r5.relay_latency
            .update_relay(official_b.clone(), Duration::from_millis(10), Probe::Https);
        client.add_report_history_and_set_preferred_relay(&mut r5);
        assert_eq!(r5.preferred_relay, Some(custom_high));
    }
}

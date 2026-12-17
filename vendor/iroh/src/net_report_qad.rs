//! MioCube's periodic QAD round. On-demand sampling has its own clock and
//! shares its destination budget with STUN, not with these queues.

use std::{collections::BTreeSet, io, sync::Arc};

use futures_util::{StreamExt, stream};
use iroh_dns::dns::DnsResolver;
use iroh_relay::{ObservationFamily, RelayConfig, RelayMap, quic::QuicClient};
use n0_future::time::{self, Duration, Instant};
use tokio_util::sync::CancellationToken;
use tracing::{debug, trace};

use super::{
    IfStateDetails, ObservationDestinations, Probe, ProbeReport, QAD_PROBE_TIMEOUT,
    QUIC_ADDR_DISC_CLOSE_CODE, QUIC_ADDR_DISC_CLOSE_REASON, QadConn, QadConns, QadProbeReport,
    SocketState, resolve_mapping_observer, run_probe_v4, run_probe_v6,
};
use crate::endpoint::nat_plan::MAX_OBSERVATIONS;

// A concurrency window, not a cap on the number of eligible stations.
const MAX_RELAYS: usize = 5;

const SAMPLE_TARGET: usize = 2;
const HEDGE_DELAY: Duration = Duration::from_millis(100);

fn sample_stream<S: futures_util::Stream + Unpin>(
    mut stream: S,
    incremental: bool,
    success: impl Fn(&S::Item) -> bool,
) -> impl futures_util::Stream<Item = S::Item> + Unpin {
    let mut successes = 0;
    stream::poll_fn(move |cx| {
        if incremental && successes >= SAMPLE_TARGET {
            return std::task::Poll::Ready(None);
        }
        let item = std::task::ready!(stream.poll_next_unpin(cx));
        if item.as_ref().is_some_and(&success) {
            successes += 1;
        }
        std::task::Poll::Ready(item)
    })
}

fn station_budget(stations: usize) -> Duration {
    let waves = stations.min(MAX_OBSERVATIONS).div_ceil(MAX_RELAYS).max(1);
    QAD_PROBE_TIMEOUT / waves as u32
}

struct Round<'a> {
    client: &'a QuicClient,
    dns: &'a DnsResolver,
    shutdown: &'a CancellationToken,
    deadline: Instant,
    v4: ObservationDestinations,
    v6: ObservationDestinations,
}

impl Round<'_> {
    async fn probe(
        &self,
        relay: Arc<RelayConfig>,
        family: ObservationFamily,
    ) -> io::Result<(QadProbeReport, QadConn)> {
        let (relay, destination) = resolve_mapping_observer(relay, self.dns, family).await?;
        if Instant::now() >= self.deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "periodic QAD round expired before dial",
            ));
        }
        let destinations = match family {
            ObservationFamily::Ipv4 => &self.v4,
            ObservationFamily::Ipv6 => &self.v6,
        };
        if !destinations.admit(destination) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "duplicate or over-budget periodic observer",
            ));
        }
        let client = self.client.clone();
        let dns = self.dns.clone();
        let cancel = self.shutdown.child_token();
        match family {
            ObservationFamily::Ipv4 => run_probe_v4(relay, client, dns, cancel, None).await,
            ObservationFamily::Ipv6 => run_probe_v6(relay, client, dns, cancel, None).await,
        }
        .map_err(io::Error::other)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run(
    conns: &mut QadConns,
    socket: &SocketState,
    relay_map: &RelayMap,
    probes: &BTreeSet<Probe>,
    if_state: &IfStateDetails,
    do_full: bool,
    shutdown: &CancellationToken,
    mut on_family_ready: impl FnMut(&[ProbeReport]),
) -> Vec<ProbeReport> {
    let Some(client) = &socket.quic_client else {
        return Vec::new();
    };

    if do_full {
        conns.clear();
    }
    for slot in [&mut conns.v4, &mut conns.v6] {
        if let Some((url, conn)) = slot.as_ref()
            && let Some(reason) = conn.conn.close_reason()
        {
            trace!(?url, "QAD conn closed: {}", reason);
            slot.take();
        }
    }

    let v4 = conns.current_v4();
    let v6 = conns.current_v6();
    // A host interface does not imply the endpoint has a transport for it.
    let need_v4 = v4.is_none() && if_state.have_v4 && probes.contains(&Probe::QadIpv4);
    let need_v6 = v6.is_none() && if_state.have_v6 && probes.contains(&Probe::QadIpv6);
    let mut reports: Vec<_> = v4.into_iter().chain(v6).collect();
    if !need_v4 && !need_v6 {
        return reports;
    }

    let relays = relay_map.relays::<Vec<_>>();
    let budget = station_budget(relays.len());
    let round = &Round {
        client,
        dns: &socket.dns_resolver,
        shutdown,
        deadline: Instant::now() + QAD_PROBE_TIMEOUT,
        v4: ObservationDestinations::new(MAX_OBSERVATIONS),
        v6: ObservationDestinations::new(MAX_OBSERVATIONS),
    };
    let incremental = conns.incremental_sample;
    let hedge_at = Instant::now() + HEDGE_DELAY;
    let queue = |family, needed| {
        let stations = if needed { relays.as_slice() } else { &[] };
        let probes = stream::iter(stations.iter().cloned().enumerate())
            .map(move |(index, relay)| async move {
                if incremental && index >= SAMPLE_TARGET {
                    time::sleep_until(hedge_at).await;
                }
                let operation = round.probe(relay, family);
                let result = periodic_qad_probe(round.deadline, budget, operation).await;
                result
            })
            .buffer_unordered(MAX_RELAYS);
        sample_stream(probes, incremental, |result| matches!(result, Some(Ok(_))))
    };

    let mut v4_stream = queue(ObservationFamily::Ipv4, need_v4);
    let mut v6_stream = queue(ObservationFamily::Ipv6, need_v6);
    let mut v4_done = !need_v4;
    let mut v6_done = !need_v6;
    let mut v4_hits = 0usize;
    let mut v6_hits = 0usize;
    let mut partial_published = false;
    let expired = time::sleep_until(round.deadline);
    tokio::pin!(expired);
    while !v4_done || !v6_done {
        let item = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            _ = &mut expired => break,
            next = v4_stream.next(), if !v4_done => match next {
                Some(result) => Some((ObservationFamily::Ipv4, result)),
                None => {
                    v4_done = true;
                    if !v6_done && !partial_published && v4_hits > 0 {
                        partial_published = true;
                        on_family_ready(&reports);
                    }
                    None
                }
            },
            next = v6_stream.next(), if !v6_done => match next {
                Some(result) => Some((ObservationFamily::Ipv6, result)),
                None => {
                    v6_done = true;
                    if !v4_done && !partial_published && v6_hits > 0 {
                        partial_published = true;
                        on_family_ready(&reports);
                    }
                    None
                }
            },
        };
        let Some((family, result)) = item else {
            continue;
        };
        match result {
            Some(Ok((report, conn))) => {
                let url = report.relay.clone();
                let slot = match family {
                    ObservationFamily::Ipv4 => {
                        v4_hits += 1;
                        reports.push(ProbeReport::QadIpv4(report));
                        &mut conns.v4
                    }
                    ObservationFamily::Ipv6 => {
                        v6_hits += 1;
                        reports.push(ProbeReport::QadIpv6(report));
                        &mut conns.v6
                    }
                };
                if slot.is_none() {
                    *slot = Some((url, conn));
                } else {
                    conn.conn
                        .close(QUIC_ADDR_DISC_CLOSE_CODE, QUIC_ADDR_DISC_CLOSE_REASON);
                }
            }
            Some(Err(error)) => debug!(?family, "QAD station failed: {error:#}"),
            None => debug!(?family, "QAD station time slice expired"),
        }
    }
    reports
}

/// Do not start a queued station after the round has expired. Tokio's timeout
/// polls the operation first, even when given a zero duration.
async fn periodic_qad_probe<F: std::future::Future>(
    deadline: Instant,
    budget: Duration,
    operation: F,
) -> Option<F::Output> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return None;
    }
    time::timeout(remaining.min(budget), operation).await.ok()
}

#[cfg(all(test, with_crypto_provider))]
mod tests {
    use std::net::Ipv4Addr;

    use iroh_relay::tls::{CaTlsConfig, default_provider};
    use n0_error::Result;

    use super::*;
    use crate::net_report::{Client, Options, QuicConfig, test_utils};

    #[tokio::test]
    async fn incremental_sampling_refills_failures_and_stops_at_two_successes() {
        let input = [false, true, false, true, true];
        for incremental in [true, false] {
            let reports = sample_stream(stream::iter(input), incremental, |ok| *ok)
                .collect::<Vec<_>>()
                .await;
            assert_eq!(reports, &input[..if incremental { 4 } else { 5 }]);
        }
    }

    #[test]
    fn station_budget_tracks_waves_up_to_the_destination_limit() {
        assert_eq!(station_budget(MAX_RELAYS), QAD_PROBE_TIMEOUT);
        assert_eq!(station_budget(MAX_RELAYS + 1), QAD_PROBE_TIMEOUT / 2);
        assert_eq!(station_budget(usize::MAX), station_budget(MAX_OBSERVATIONS));
    }

    #[tokio::test(start_paused = true)]
    async fn periodic_qad_respects_station_and_round_deadlines() {
        let started = Instant::now();
        let deadline = started + QAD_PROBE_TIMEOUT;
        let slice = station_budget(MAX_RELAYS + 1);
        let slow = periodic_qad_probe(deadline, slice, async {
            time::sleep(slice + Duration::from_secs(1)).await;
            true
        })
        .await;
        assert_eq!(slow, None);
        assert!(Instant::now() >= started + slice);
        assert_eq!(
            periodic_qad_probe(deadline, slice, async { true }).await,
            Some(true)
        );

        time::sleep_until(deadline).await;
        let mut polled = false;
        let late = periodic_qad_probe(deadline, slice, async {
            polled = true;
            true
        })
        .await;
        assert_eq!(late, None);
        assert!(!polled, "an expired round must not start another station");
    }

    #[tokio::test]
    async fn qad_skips_disabled_family_but_keeps_dns_fallback_when_enabled() {
        use std::{
            net::Ipv6Addr,
            sync::atomic::{AtomicUsize, Ordering},
        };

        use iroh_dns::dns::{BoxIter, DnsError, Resolver, TxtRecordData};
        use n0_future::boxed::BoxFuture;
        use tokio::sync::Notify;

        #[derive(Clone, Debug)]
        struct PendingResolver {
            v4_lookups: Arc<AtomicUsize>,
            v6_lookups: Arc<AtomicUsize>,
            v6_started: Arc<Notify>,
        }

        impl Resolver for PendingResolver {
            fn lookup_ipv4(&self, _host: String) -> BoxFuture<Result<BoxIter<Ipv4Addr>, DnsError>> {
                self.v4_lookups.fetch_add(1, Ordering::Relaxed);
                Box::pin(std::future::pending())
            }

            fn lookup_ipv6(&self, _host: String) -> BoxFuture<Result<BoxIter<Ipv6Addr>, DnsError>> {
                self.v6_lookups.fetch_add(1, Ordering::Relaxed);
                self.v6_started.notify_one();
                Box::pin(std::future::pending())
            }

            fn lookup_txt(
                &self,
                _host: String,
            ) -> BoxFuture<Result<BoxIter<TxtRecordData>, DnsError>> {
                panic!("QAD does not use TXT lookups")
            }

            fn clear_cache(&self) {}

            fn reset(&self) -> Box<dyn Resolver> {
                Box::new(self.clone())
            }
        }

        let resolver = PendingResolver {
            v4_lookups: Arc::new(AtomicUsize::new(0)),
            v6_lookups: Arc::new(AtomicUsize::new(0)),
            v6_started: Arc::new(Notify::new()),
        };
        let dns = DnsResolver::custom(resolver.clone());
        let (server, mut relay) = test_utils::relay().await;
        relay.url = "https://localhost/".parse().unwrap();
        relay.quic.as_mut().unwrap().dial_addresses.ipv4 = Some(Ipv4Addr::LOCALHOST);
        let mut v6_relay = relay.clone();
        let v6_addresses = &mut v6_relay.quic.as_mut().unwrap().dial_addresses;
        v6_addresses.ipv4 = None;
        v6_addresses.ipv6 = Some(Ipv6Addr::LOCALHOST);
        let relay_map = RelayMap::from(relay);
        let ep = noq::Endpoint::client((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let tls = CaTlsConfig::insecure_skip_verify()
            .client_config(default_provider())
            .unwrap();
        let qad = QuicConfig {
            client: QuicClient::new(ep.clone(), tls.clone()),
            ipv4: true,
            ipv6: false,
        };
        let options = Options::new(tls.clone()).quic_config(Some(qad.clone()));
        let mut client = Client::new(dns.clone(), relay_map.clone(), options, Default::default());
        let if_state = IfStateDetails::fake();
        let reports = time::timeout(
            Duration::from_secs(5),
            client.spawn_qad_probes(&if_state, true, CancellationToken::new()),
        )
        .await
        .expect("an unavailable family must not delay the IPv4 result");
        assert!(
            reports
                .iter()
                .any(|report| matches!(report, ProbeReport::QadIpv4(_)))
        );
        assert_eq!(resolver.v4_lookups.load(Ordering::Relaxed), 0);
        assert_eq!(resolver.v6_lookups.load(Ordering::Relaxed), 0);
        drop(client);

        let options = Options::new(tls.clone()).quic_config(Some(QuicConfig {
            ipv6: true,
            ..qad.clone()
        }));
        let mut client = Client::new(dns.clone(), relay_map, options, Default::default());
        let cancel = CancellationToken::new();
        let stop_after_dns = async {
            time::timeout(Duration::from_secs(5), resolver.v6_started.notified())
                .await
                .expect("enabled IPv6 must use DNS when no address is configured");
            cancel.cancel();
        };
        let (reports, ()) = tokio::join!(
            client.spawn_qad_probes(&if_state, true, cancel.clone()),
            stop_after_dns,
        );
        assert!(resolver.v6_lookups.load(Ordering::Relaxed) > 0);
        drop(reports);
        drop(client);

        let options = Options::new(tls).quic_config(Some(QuicConfig {
            ipv4: false,
            ipv6: true,
            ..qad
        }));
        let mut client = Client::new(dns, RelayMap::from(v6_relay), options, Default::default());
        let reports = time::timeout(
            Duration::from_secs(5),
            client.spawn_qad_probes(&if_state, true, CancellationToken::new()),
        )
        .await
        .expect("a disabled IPv4 family must not start a DNS lookup");
        assert!(reports.is_empty());
        assert_eq!(resolver.v4_lookups.load(Ordering::Relaxed), 0);
        drop(client);
        ep.close(0u32.into(), b"QAD family test complete");
        ep.wait_idle().await;
        server.shutdown().await.unwrap();
    }
}

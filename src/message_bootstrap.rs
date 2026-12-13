//! Private relay candidate preparation for the common coordinator.
use crate::admission_gate::AdmissionGate;
use iroh::{RelayUrl, TransportAddr, endpoint::PathId};
use std::{
    io::{self, Write},
    time::Duration,
};

/// The local route identity on the original connection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RelayPath {
    pub(crate) url: RelayUrl,
    pub(crate) id: PathId,
}

impl RelayPath {
    fn on_selected(selected: &RelayUrl, addr: &TransportAddr, id: PathId) -> Option<Self> {
        match addr {
            TransportAddr::Relay(url) if url == selected => Some(Self {
                url: url.clone(),
                id,
            }),
            _ => None,
        }
    }
}

fn local_relay_offer(
    published: &iroh::EndpointAddr,
    resources: &crate::resources::ResourceConfig,
) -> io::Result<Vec<iroh::RelayUrl>> {
    crate::member_path_protocol::pack_relay_offer(
        published
            .relay_urls()
            .filter(|url| resources.allows(url.as_str(), crate::resources::ResourceUse::DataRelay)),
    )
}

fn debug_relay_check(
    connection: &iroh::endpoint::ControlHandle,
    gate: &AdmissionGate,
    resources: &crate::resources::ResourceConfig,
    phase: &str,
    mut details: serde_json::Value,
) {
    use n0_watcher::Watcher;
    let home = connection.home_relay_status().get();
    let paths = connection.paths();
    let selected = paths.iter().find(|path| path.is_selected());
    let selected_kind = match selected.as_ref().map(|path| path.remote_addr()) {
        Some(TransportAddr::Relay(_)) => "relay",
        Some(TransportAddr::Custom(address))
            if address.id() == crate::member_transport::TRANSPORT_ID =>
        {
            "signal"
        }
        Some(TransportAddr::Ip(_)) => "ip",
        Some(_) => "other",
        None => "none",
    };
    details["tag"] = serde_json::json!("DEBUG-mio76-relay");
    details["phase"] = serde_json::json!(phase);
    details["sideClient"] = serde_json::json!(connection.side().is_client());
    details["memberOpen"] = serde_json::json!(connection.close_reason().is_none());
    details["gateValid"] = serde_json::json!(gate.allows_member_path_upgrade(connection));
    details["configuredPermittedCount"] = serde_json::json!(
        resources
            .relay_map(crate::resources::ResourceUse::DataRelay)
            .ok()
            .map(|map| map.urls::<Vec<_>>().len())
    );
    details["localPublishedCount"] = serde_json::json!(connection.addr().relay_urls().count());
    details["localConnectedCount"] =
        serde_json::json!(home.iter().filter(|status| status.is_connected()).count());
    details["localRelayErrorCount"] = serde_json::json!(
        home.iter()
            .filter(|status| status.last_error().is_some())
            .count()
    );
    details["relayPathCount"] =
        serde_json::json!(paths.iter().filter(|path| path.is_relay()).count());
    details["permittedRelayPathCount"] = serde_json::json!(paths.iter().filter(|path| matches!(path.remote_addr(), TransportAddr::Relay(url) if resources.allows(url.as_str(), crate::resources::ResourceUse::DataRelay))).count());
    details["selectedRouteKind"] = serde_json::json!(selected_kind);
    details
        .as_object_mut()
        .unwrap()
        .retain(|_, value| !value.is_null());
    let _ = writeln!(std::io::stderr(), "[DEBUG-mio76-relay] {details}");
}

fn relay_probe_debug_details(
    connection: &iroh::endpoint::ControlHandle,
    exact_path: Option<PathId>,
    elapsed_ms: u128,
    stage_remaining_ms: Option<u128>,
    started_utc_ms: Option<u128>,
) -> serde_json::Value {
    let mut details = serde_json::json!({"elapsedMs":elapsed_ms});
    details["stageRemainingMs"] = serde_json::json!(stage_remaining_ms);
    details["startedUtcMs"] = serde_json::json!(started_utc_ms);
    details["callerRemainingMs"] =
        serde_json::json!(connection.caller_deadline().map(|deadline| {
            deadline
                .saturating_duration_since(n0_future::time::Instant::now())
                .as_millis()
        }));
    if let Some(exact_path) = exact_path {
        let paths = connection.paths();
        let path = paths.get(exact_path);
        details["exactProbePathPresent"] = serde_json::json!(path.is_some());
        if let Some(path) = path {
            let stats = path.stats();
            details["probePathSelected"] = serde_json::json!(path.is_selected());
            details["probePathRttMicros"] = serde_json::json!(stats.rtt.as_micros());
            details["probePingTx"] = serde_json::json!(stats.frame_tx.ping);
            details["probePingRx"] = serde_json::json!(stats.frame_rx.ping);
            details["probeAckTx"] = serde_json::json!(stats.frame_tx.acks);
            details["probeAckRx"] = serde_json::json!(stats.frame_rx.acks);
            details["probePathAckTx"] = serde_json::json!(stats.frame_tx.path_acks);
            details["probePathAckRx"] = serde_json::json!(stats.frame_rx.path_acks);
            details["probeDatagramsTx"] = serde_json::json!(stats.udp_tx.datagrams);
            details["probeDatagramsRx"] = serde_json::json!(stats.udp_rx.datagrams);
            details["probeBytesTx"] = serde_json::json!(stats.udp_tx.bytes);
            details["probeBytesRx"] = serde_json::json!(stats.udp_rx.bytes);
            details["probeLostPackets"] = serde_json::json!(stats.lost_packets);
        }
    }
    details
        .as_object_mut()
        .unwrap()
        .retain(|_, value| !value.is_null());
    details
}

pub(crate) async fn prepare_relay_control(
    connection: &iroh::endpoint::ControlHandle,
    gate: &AdmissionGate,
    resources: &crate::resources::ResourceConfig,
    log: crate::connection_coordinator::connection_diagnostic::AttemptLog,
) -> io::Result<RelayPath> {
    let check = || {
        if !gate.allows_member_path_upgrade(connection) || connection.close_reason().is_some() {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "relay member scope changed",
            ))
        } else {
            Ok(())
        }
    };
    debug_relay_check(connection, gate, resources, "entry", serde_json::json!({}));
    check()?;
    let permits = |url: &iroh::RelayUrl| {
        resources.allows(url.as_str(), crate::resources::ResourceUse::DataRelay)
    };
    let local = local_relay_offer(&connection.addr(), resources)?;
    let local_snapshot_count = local.len();
    debug_relay_check(
        connection,
        gate,
        resources,
        "begin",
        serde_json::json!({"localCandidateCount":local_snapshot_count}),
    );
    let exchange = crate::member_path_protocol::RelayValidation::begin(connection, local).await?;
    debug_relay_check(
        connection,
        gate,
        resources,
        "exchange",
        serde_json::json!({"localCandidateCount":local_snapshot_count,"remoteCandidateCount":exchange.candidates.len(),"mutuallyAllowedCount":exchange.candidates.iter().filter(|url| permits(url)).count()}),
    );
    let stream_id = exchange.stream_id.clone();
    let mut opening = None;
    let mut fresh = None;
    // Keep the fresh proof until both peers finish their validation.
    let validation = async {
        let remote = exchange.select_relay(permits)?;
        let started = tokio::time::Instant::now();
        let deadline = started + Duration::from_secs(6);
        let started_utc_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|value| value.as_millis());
        let probe_details = |id: Option<PathId>| {
            relay_probe_debug_details(
                connection,
                id,
                started.elapsed().as_millis(),
                Some(
                    deadline
                        .saturating_duration_since(tokio::time::Instant::now())
                        .as_millis(),
                ),
                started_utc_ms,
            )
        };
        use futures_util::StreamExt;
        use n0_watcher::Watcher;
        let mut paths_changed = connection.path_events();
        let mut authorization = gate.path_qualification(connection).map(|p| p.updates());
        let mut opened = false;
        let mut samples = [1, 2, 4, 6].into_iter().peekable();
        loop {
            check()?;
            if connection.side().is_client() && !opened && fresh.is_none() {
                if fresh.is_none() && opening.is_none() {
                    opening =
                        Some(log.phase("path-open", serde_json::json!({"routeKind":"relay"})));
                }
                match connection.open_control_relay_path(remote.clone()).await {
                    Ok(()) => opened = true,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => return Err(error),
                }
            }
            let paths = connection.paths();
            let probe_id = fresh.as_ref().map(|(id, _, _)| *id);
            let candidate = paths.iter().find_map(|path| {
                if probe_id.is_some_and(|id| path.id() != id) {
                    return None;
                }
                RelayPath::on_selected(&remote, path.remote_addr(), path.id())
                    .map(|relay| (path, relay))
            });
            if let Some((path, relay)) = candidate {
                if fresh.is_none() {
                    if let Some(phase) = opening.take() {
                        phase.finish_with(
                            "succeeded",
                            serde_json::json!({"pathId":relay.id.to_string()}),
                        );
                    }
                    let probe = path.start_scoped_probe()?;
                    let mut details = probe_details(Some(relay.id));
                    details["freshProbeIssued"] = serde_json::json!(true);
                    details["probeWatermark"] = serde_json::json!(probe.watermark());
                    debug_relay_check(connection, gate, resources, "probe-start", details);
                    fresh = Some((relay.id, probe, started.elapsed().as_millis()));
                }
                let (_, probe, probe_started) = fresh.as_ref().unwrap();
                if probe.is_acknowledged().map_err(io::Error::other)? {
                    let mut details = probe_details(Some(relay.id));
                    details["freshAck"] = serde_json::json!(true);
                    details["probeWatermark"] = serde_json::json!(probe.watermark());
                    debug_relay_check(connection, gate, resources, "probe-ack", details);
                    let observation = serde_json::json!({
                        "pathId": relay.id.to_string(),
                        "freshProbeStartedMs": probe_started,
                        "freshAckMs": started.elapsed().as_millis(),
                        "probeWatermark": probe.watermark(),
                        "freshAck": true,
                    });
                    return Ok((relay, observation));
                }
            } else if probe_id.is_some() {
                return Err(io::Error::other("relay probe path changed"));
            }
            if samples
                .next_if(|seconds| started.elapsed() >= Duration::from_secs(*seconds))
                .is_some()
            {
                let mut details = probe_details(probe_id);
                if let Some((_, probe, _)) = fresh.as_ref() {
                    details["probeWatermark"] = serde_json::json!(probe.watermark());
                    details["freshAck"] = serde_json::json!(probe.is_acknowledged().ok());
                }
                debug_relay_check(connection, gate, resources, "probe-progress", details);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "relay data validation timed out",
                ));
            }
            let sample_at = samples
                .peek()
                .map_or(deadline, |s| started + Duration::from_secs(*s));
            tokio::select! {
                _ = tokio::time::sleep_until(sample_at.min(deadline)) => {}
                _ = connection.closed() => return Err(io::ErrorKind::NotConnected.into()),
                event = paths_changed.next() => {
                    if event.is_none() {
                        return Err(io::ErrorKind::NotConnected.into());
                    }
                }
                _ = async {
                    if let Some(updates) = &mut authorization {
                        let _ = updates.updated().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
                result = async { fresh.as_ref().unwrap().1.wait_acknowledged().await },
                    if fresh.is_some() => result.map_err(io::Error::other)?,
                _ = tokio::time::sleep(Duration::from_millis(40)),
                    if connection.side().is_client() && !opened && fresh.is_none() => {}
            }
        }
    }
    .await;
    if let Some(phase) = opening {
        phase.finish("failed");
    }
    debug_relay_check(
        connection,
        gate,
        resources,
        "validation-end",
        serde_json::json!({"localCandidateCount":local_snapshot_count,"validationOk":validation.is_ok(),"errorKind":validation.as_ref().err().map(|error|format!("{:?}",error.kind()))}),
    );
    if let Err(error) = &validation {
        let _ = writeln!(
            std::io::stderr(),
            "MESSAGE_RELAY_VALIDATION_FAILED stable_id={} error={error}",
            connection.stable_id()
        );
    }
    // The wire needs only success/failure; keep the local result for the handoff.
    let status = validation
        .as_ref()
        .map(|_| ())
        .map_err(|error| io::Error::from(error.kind()));
    let finished = exchange.finish(connection, status).await;
    debug_relay_check(
        connection,
        gate,
        resources,
        "finish",
        serde_json::json!({"finishOk":finished.is_ok(),"errorKind":finished.as_ref().err().map(|error|format!("{:?}",error.kind()))}),
    );
    let (relay, observation) = validation?;
    let continuity = finished?;
    check()?;
    let _ = writeln!(
        std::io::stderr(),
        "{}",
        serde_json::json!({"event":"relay-path", "stableId":connection.stable_id(),"privateStreamId":stream_id,
            "stableUnchanged":continuity.stable_unchanged,"bindingUnchanged":continuity.binding_unchanged,"probe":observation,
            "relayFramesAfterConfirmation":connection.paths().iter().filter(|path|path.is_relay()).map(|path|serde_json::json!({"pathId":path.id().to_string(),"selected":path.is_selected(),"streamSent":path.stats().frame_tx.stream,"streamReceived":path.stats().frame_rx.stream})).collect::<Vec<_>>()})
    );
    let _ = writeln!(
        std::io::stderr(),
        "MESSAGE_RELAY_VALIDATED stable_id={} peer={} paths={:?}",
        connection.stable_id(),
        connection.remote_id(),
        connection.paths()
    );
    Ok(relay)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::{Resource, ResourceConfig, ResourceTable, ResourceUse};

    #[test]
    fn probe_binds_the_selected_url_even_when_another_relay_is_permitted() {
        let selected: RelayUrl = "https://relay.test/selected".parse().unwrap();
        let other: RelayUrl = "https://relay.test/other".parse().unwrap();
        let resources = ResourceConfig::with_defaults(ResourceTable {
            revision: 1,
            resources: vec![Resource {
                url: selected.to_string(),
                uses: [ResourceUse::DataRelay].into(),
                limitation: String::new(),
            }],
        });
        assert!(resources.allows(other.as_str(), ResourceUse::DataRelay));
        let paths = [
            (PathId::from(2u8), TransportAddr::Relay(other)),
            (PathId::from(7u8), TransportAddr::Relay(selected.clone())),
        ];
        let candidate =
            |(id, addr): &(PathId, TransportAddr)| RelayPath::on_selected(&selected, addr, *id);
        assert_eq!(paths[..1].iter().find_map(candidate), None);
        assert_eq!(
            paths.iter().find_map(candidate),
            Some(RelayPath {
                url: selected,
                id: PathId::from(7u8)
            })
        );
    }

    #[test]
    fn offer_backfills_only_from_published_data_relay_grants() {
        let urls: Vec<iroh::RelayUrl> = [
            format!("https://a.test/{}/", "x".repeat(1024)),
            "https://b.test/".into(),
            "https://c.test/".into(),
            "https://unpublished.test/".into(),
        ]
        .iter()
        .map(|url| url.parse().unwrap())
        .collect();
        let mut resources = ResourceConfig::with_defaults(ResourceTable {
            revision: 1,
            resources: urls
                .iter()
                .map(|url| Resource {
                    url: url.to_string(),
                    uses: [ResourceUse::DataRelay, ResourceUse::Signaling].into(),
                    limitation: String::new(),
                })
                .collect(),
        });
        resources
            .disabled
            .insert((urls[1].to_string(), ResourceUse::DataRelay));
        let published = iroh::EndpointAddr::new(iroh::SecretKey::generate().public())
            .with_addrs(urls[..3].iter().cloned().map(TransportAddr::Relay));
        assert_eq!(
            local_relay_offer(&published, &resources).unwrap(),
            urls[2..3]
        );
    }
}

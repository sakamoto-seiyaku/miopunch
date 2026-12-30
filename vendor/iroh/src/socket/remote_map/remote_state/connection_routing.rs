//! Connection-scoped routing adapters. Ordinary peer hints, exact restricted
//! routes and member stream/health publication share only the resulting selection.
use super::*;

/// Counters from one binding at one instant. Selection and streaming use
/// different congestion signals; neither is an estimate of packet loss.
#[derive(Clone, Copy, Debug)]
#[allow(unreachable_pub)]
pub struct TransportSample {
    /// Current estimate, including the initial estimate before the first ACK.
    pub rtt: Duration,
    /// ACK-backed estimate for diagnostics.
    pub measured_rtt: Option<Duration>,
    /// Minimum measured RTT on this path.
    pub min_rtt: Option<Duration>,
    /// Sent datagrams.
    pub tx_datagrams: u64,
    /// Received datagrams.
    pub rx_datagrams: u64,
    /// Cumulative packet losses.
    pub lost_packets: u64,
    /// No loss reading before the first datagram was sent.
    pub measured_lost_packets: Option<u64>,
    /// Selection counter after removing spurious events.
    pub effective_congestion_events: u64,
    /// Streaming counter, differenced without subtracting spurious events.
    pub raw_congestion_events: u64,
    /// Cumulative spurious events for diagnostics.
    pub spurious_congestion_events: u64,
    /// Consecutive probe timeouts, not cumulative.
    pub pto_count: u32,
    /// Congestion window in bytes.
    pub cwnd_bytes: u64,
    /// Current maximum datagram size.
    pub current_mtu: u16,
}

impl Path<'_> {
    /// Decode a remote carrier without evidence of a local binding.
    pub fn observe_address(
        address: &TransportAddr,
        interfaces: Option<&netwatch::interfaces::State>,
        custom_socket: impl Fn(&iroh_base::CustomAddr) -> Option<SocketAddr>,
    ) -> Option<(SocketAddr, Option<netwatch::AddressScope>)> {
        Self::observe_bound_address(address, None, interfaces, custom_socket)
    }

    /// Decode an IP-bearing carrier using the source of this particular path,
    /// including the binding retained by a closed-path event.
    pub fn observe_bound_address(
        address: &TransportAddr,
        local_ip: Option<IpAddr>,
        interfaces: Option<&netwatch::interfaces::State>,
        custom_socket: impl Fn(&iroh_base::CustomAddr) -> Option<SocketAddr>,
    ) -> Option<(SocketAddr, Option<netwatch::AddressScope>)> {
        Self::observe_bound_address_with_interface(address, local_ip, None, interfaces, custom_socket)
    }

    /// Decode an IP-bearing carrier using the source and optional pinned egress
    /// interface of this path, classifying scope against live OS routing when available.
    pub fn observe_bound_address_with_interface(
        address: &TransportAddr,
        local_ip: Option<IpAddr>,
        pinned_interface_index: Option<u32>,
        interfaces: Option<&netwatch::interfaces::State>,
        custom_socket: impl Fn(&iroh_base::CustomAddr) -> Option<SocketAddr>,
    ) -> Option<(SocketAddr, Option<netwatch::AddressScope>)> {
        let socket = match address {
            TransportAddr::Ip(socket) => *socket,
            TransportAddr::Custom(addr) => custom_socket(addr)?,
            _ => return None,
        };
        let scope = member_udp::scope_with_routed_state(
            local_ip,
            pinned_interface_index,
            socket.ip(),
            interfaces,
        );
        Some((socket, scope))
    }

    /// Replay cumulative transport counters without exposing the stats layout.
    #[cfg(feature = "miocube-test-hooks")]
    #[doc(hidden)]
    pub fn test_transport_sample(tx: u64, lost: u64, raw: u64, spurious: u64) -> TransportSample {
        let mut stats = PathStats::default();
        stats.udp_tx.datagrams = tx;
        stats.lost_packets = lost;
        stats.congestion_events = raw;
        stats.spurious_congestion_events = spurious;
        Self::sample_stats(&stats)
    }

    /// Observe a live path using the same projection as the connection selector.
    pub fn transport_sample(&self) -> TransportSample {
        Self::sample_stats(&self.stats())
    }

    /// Project a retained snapshot, including the last sample of a closed path.
    pub fn sample_stats(stats: &PathStats) -> TransportSample {
        TransportSample {
            rtt: stats.rtt,
            measured_rtt: stats.acknowledgment.map(|_| stats.rtt),
            min_rtt: stats.min_rtt,
            tx_datagrams: stats.udp_tx.datagrams,
            rx_datagrams: stats.udp_rx.datagrams,
            lost_packets: stats.lost_packets,
            measured_lost_packets: (stats.udp_tx.datagrams > 0).then_some(stats.lost_packets),
            effective_congestion_events: stats
                .congestion_events
                .saturating_sub(stats.spurious_congestion_events),
            raw_congestion_events: stats.congestion_events,
            spurious_congestion_events: stats.spurious_congestion_events,
            pto_count: stats.pto_count,
            cwnd_bytes: stats.cwnd,
            current_mtu: stats.current_mtu,
        }
    }
}

/// Read-only facts about a qualified binding. No socket or routing capability.
#[derive(Debug)]
#[allow(unreachable_pub)]
pub struct PathObservation {
    /// Connection-local path number.
    pub path_id: u32,
    /// Remote carrier, without any local binding information.
    pub remote: TransportAddr,
    /// Canonical source IP, if known.
    pub local_ip: Option<IpAddr>,
    /// Peer IP on an IP-addressed carrier.
    pub remote_ip: Option<IpAddr>,
    /// Interface-aware scope at observation time.
    pub scope: Option<netwatch::AddressScope>,
    /// The peer address is also one of our reflexive addresses.
    pub hairpin: bool,
    /// Current binding, including the original socket.
    pub current: bool,
    /// Unacknowledged traffic without recovery evidence.
    pub suspect: bool,
    /// ACK within the current health window.
    pub fresh_ack: bool,
    /// Latest peer availability and connection-local sequence. Observing a
    /// status does not consume it; the same sequence survives reevaluation.
    pub peer_available: Option<(bool, u64)>,
    /// Counters for this binding.
    pub sample: TransportSample,
}

/// One synchronous selector invocation. The private bindings never leave iroh.
#[derive(Debug)]
#[allow(unreachable_pub)]
pub struct QualifiedRound<'a> {
    identity: (usize, u64),
    paths: Vec<(PathSelectionData<'a>, PathObservation)>,
    /// Whether this connection participates in member coordination.
    pub member: bool,
    /// Whether this endpoint is the client.
    pub client: Option<bool>,
    /// Includes a suspect current binding even if its stats disappeared.
    pub current_suspect: bool,
}

#[allow(unreachable_pub)]
impl QualifiedRound<'_> {
    /// Borrow the connection and network generations. The borrow identifies
    /// this exact invocation, even if the next one has identical generations.
    pub fn identity(&self) -> &(usize, u64) {
        &self.identity
    }

    /// Stable order for both the primary and stream decisions.
    pub fn observations(&self) -> impl Iterator<Item = &PathObservation> {
        self.paths.iter().map(|(_, observation)| observation)
    }

    /// Resolve against the very same borrowed slice, never another enumeration
    /// of live paths. The actor still rechecks qualification before activation.
    pub fn resolve(
        &self,
        identity: &(usize, u64),
        primary: Option<usize>,
        streams: &[usize],
    ) -> PathSelection {
        let mut selection = PathSelection::none();
        if !std::ptr::eq(identity, &self.identity)
            || primary
                .into_iter()
                .chain(streams.iter().copied())
                .any(|i| i >= self.paths.len())
        {
            return selection;
        }
        if let Some(i) = primary {
            selection.set(&self.paths[i].0);
        }
        for &i in streams {
            selection.push_stream_path(&self.paths[i].0);
        }
        selection
    }
}

#[cfg_attr(not(feature = "unstable-custom-transports"), allow(unreachable_pub))]
impl<'a> PathSelectionContext<'a> {
    /// Capture only this connection's qualified paths. The caller supplies
    /// its address codec, not a way to create or authorize additional paths.
    pub fn qualified_round(
        &self,
        custom_socket: impl Fn(&iroh_base::CustomAddr) -> Option<SocketAddr>,
    ) -> Option<QualifiedRound<'a>> {
        let (owner, generation) = match &self.source {
            PathsSource::Connection(state) => {
                state.handle.upgrade()?;
                (Some(state.connection_id), state.observation_generation)
            }
            PathsSource::Live(_) => return None,
            #[cfg(any(test, feature = "miocube-test-hooks"))]
            PathsSource::Test { .. } => (None, 0),
        };
        let mut round = QualifiedRound {
            identity: (generation, self.member_network_generation()),
            member: self.is_member_fusion(),
            client: self.is_client(),
            current_suspect: false,
            paths: Vec::new(),
        };
        for path in self.paths() {
            let path_id = match path.member_path_key() {
                Some((id, path_id)) if Some(id) == owner => path_id,
                #[cfg(any(test, feature = "miocube-test-hooks"))]
                None if owner.is_none() => round.paths.len() as u32,
                _ => return None,
            };
            let current = self.is_current(&path);
            let suspect = path.is_suspect();
            round.current_suspect |= current && suspect;
            let Some(stats) = path.stats() else { continue };
            let local_ip = match path.network_path() {
                transports::FourTuple::Ip { local, .. } => *local,
                transports::FourTuple::Custom { local, .. } => {
                    local.as_ref().and_then(&custom_socket).map(|sa| sa.ip())
                }
                transports::FourTuple::Relay { .. } => None,
            }
            .map(|ip| ip.to_canonical())
            .filter(|ip| !ip.is_unspecified());
            let remote = path.network_path().remote().into();
            #[cfg(not(wasm_browser))]
            let pinned_interface_index = path.local_socket.and_then(|sock_id| match &self.source {
                PathsSource::Connection(state) => {
                    state.pinned_interface_index_for_noq_socket(sock_id)
                }
                _ => transports::PoolSocket::pinned_interface_for_noq_socket(sock_id),
            });
            #[cfg(wasm_browser)]
            let pinned_interface_index: Option<u32> = None;
            let address = Path::observe_bound_address_with_interface(
                &remote,
                local_ip,
                pinned_interface_index,
                self.interfaces,
                &custom_socket,
            );
            let remote_ip = address.map(|(socket, _)| socket.ip());
            let observation = PathObservation {
                path_id,
                remote,
                local_ip,
                remote_ip,
                scope: address.and_then(|(_, scope)| scope),
                hairpin: remote_ip.is_some_and(|ip| self.is_local_reflexive_ip(ip)),
                current,
                suspect,
                fresh_ack: self.has_fresh_ack(&stats),
                peer_available: path
                    .remote_status()
                    .map(|(status, seq)| (status == PathStatus::Available, seq)),
                sample: Path::sample_stats(&stats),
            };
            round.paths.push((path, observation));
        }
        Some(round)
    }

    /// Drive a production selector with measured carrier observations only.
    #[cfg(feature = "miocube-test-hooks")]
    #[doc(hidden)]
    pub fn test_observed_selection(
        selector: &dyn ConnectionPathSelector,
        current: Option<usize>,
        observations: &[(TransportAddr, Option<Duration>)],
    ) -> Option<usize> {
        let bindings: Vec<_> = observations
            .iter()
            .map(|(remote, _)| match remote {
                TransportAddr::Ip(addr) => transports::FourTuple::Ip {
                    remote: *addr,
                    local: None,
                },
                TransportAddr::Custom(addr) => transports::FourTuple::Custom {
                    remote: addr.clone(),
                    local: None,
                },
                TransportAddr::Relay(url) => transports::FourTuple::Relay {
                    url: url.clone(),
                    endpoint_id: iroh_base::SecretKey::from_bytes(&[1; 32]).public(),
                },
                _ => panic!("unsupported test carrier"),
            })
            .collect();
        let paths = bindings
            .iter()
            .zip(observations)
            .map(|(binding, (_, rtt))| {
                PathSelectionData::for_test(
                    binding,
                    rtt.map(|rtt| {
                        let mut stats = PathStats::default();
                        stats.rtt = rtt;
                        stats
                    }),
                )
            })
            .collect();
        let context = PathSelectionContext::for_test(current.map(|i| &bindings[i]), paths);
        let selection = selector.select(&context);
        let selected = selection.selected()?;
        bindings
            .iter()
            .position(|binding| *binding == selected.address)
    }
}

#[derive(Clone, Copy)]
pub(super) enum ConnectionRouting {
    Ordinary,
    Control { member: bool },
    Member,
    Data { member: bool },
}

pub(super) struct RoutingDecision {
    pub(super) selected: Option<PathId>,
    current_id: Option<PathId>,
    current: Option<PathId>,
    mode: ConnectionRouting,
    standby_on_direct: bool,
    standby_recycle_direct_custom: bool,
    health_interval: Option<Duration>,
    return_business_to_relay: bool,
}

/// Tracks qualification independently of the RTT samples used for allocation.
#[derive(Debug, Default)]
pub(super) struct DirectSplit {
    pending: Option<PendingSplit>,
}

#[derive(Debug)]
struct PendingSplit {
    original: PathId,
    spare: PathId,
    comparable_since: Option<Instant>,
}

impl DirectSplit {
    fn update(
        &mut self,
        selected: Option<PathId>,
        comparable: &[PathId],
        sending_direct: bool,
        concurrent: bool,
        (now, interval): (Instant, Duration),
        conn: &noq::Connection,
    ) -> Option<(PathId, PathId)> {
        self.update_with(
            selected,
            comparable,
            sending_direct,
            concurrent,
            (now, interval),
            |id| conn.business_on_path(id),
            |id, since| {
                conn.path_stats(id)
                    .and_then(|stats| stats.acknowledgment)
                    .is_some_and(|ack| Instant::from(ack.sent_at) > since)
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn update_with(
        &mut self,
        selected: Option<PathId>,
        comparable: &[PathId],
        sending_direct: bool,
        concurrent: bool,
        (now, interval): (Instant, Duration),
        business_on_path: impl Fn(PathId) -> bool,
        has_ack_after: impl Fn(PathId, Instant) -> bool,
    ) -> Option<(PathId, PathId)> {
        if !sending_direct || !concurrent || comparable.len() < 2 {
            self.pending = None;
            return None;
        }
        if let Some(pending) = &self.pending {
            let still_valid = comparable.contains(&pending.original)
                && comparable.contains(&pending.spare)
                && !business_on_path(pending.spare);
            if !still_valid {
                self.pending = None;
            }
        }
        if self.pending.is_none() {
            let original = selected
                .filter(|id| comparable.contains(id) && business_on_path(*id))
                .or_else(|| comparable.iter().copied().find(|id| business_on_path(*id)))
                .or_else(|| selected.filter(|id| comparable.contains(id)))
                .unwrap_or(comparable[0]);
            let spare = comparable
                .iter()
                .copied()
                .find(|id| *id != original && !business_on_path(*id))?;
            self.pending = Some(PendingSplit {
                original,
                spare,
                comparable_since: None,
            });
        }
        let pending = self.pending.as_mut()?;
        let pair = [pending.original, pending.spare];

        // Initial RTT may still reflect validation or another ACK return
        // path. Confirm comparable scores on new traffic on both bindings.
        let since = *pending.comparable_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= interval
            && pair.iter().all(|id| has_ack_after(*id, since))
        {
            self.pending = None;
            return Some((pair[0], pair[1]));
        }
        None
    }
}

impl ConnectionRouting {
    pub(super) fn for_connection(state: &ConnectionState) -> Self {
        match state.purpose {
            ConnectionPurpose::Ordinary if state.member_paths.is_some() => Self::Member,
            ConnectionPurpose::Ordinary => Self::Ordinary,
            ConnectionPurpose::Control => Self::Control {
                member: state.member_paths.is_some(),
            },
            ConnectionPurpose::Data => Self::Data {
                member: state.member_paths.is_some(),
            },
        }
    }

    fn is_member(self) -> bool {
        match self {
            Self::Member => true,
            Self::Control { member } | Self::Data { member } => member,
            Self::Ordinary => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn select(
        self,
        conn_state: &mut ConnectionState,
        conn: &noq::Connection,
        peer_selected: Option<&transports::PathBinding>,
        selector: Option<&Arc<dyn ConnectionPathSelector>>,
        interfaces: Option<&netwatch::interfaces::State>,
        local_reflexive_ips: Option<&BTreeSet<IpAddr>>,
        now: Instant,
        health_interval: Option<Duration>,
        reevaluation_interval: Option<Duration>,
    ) -> Option<RoutingDecision> {
        if matches!(self, Self::Ordinary) && selector.is_none() && peer_selected.is_none() {
            return None;
        }
        let current_id = conn_state.path_state.selected_id();
        let health_interval = health_interval.or_else(|| {
            conn_state
                .member_paths
                .as_ref()
                .map(|_| reevaluation_interval.unwrap_or(MEMBER_REEVALUATION_INTERVAL))
        });
        if let Some(interval) = health_interval
            && conn_state.purpose != ConnectionPurpose::Control
        {
            conn_state.update_path_health(&conn, now, interval);
            conn_state.confirm_member_backups(&conn, current_id, now, interval);
        }
        if let Some(member) = &mut conn_state.member_paths {
            member.refresh_idle(now);
        }
        let current = current_id.filter(|id| conn_state.path_is_qualified(*id, &conn));
        let context = PathSelectionContext::for_connection(
            current.and_then(|id| conn_state.paths.get(&id)),
            conn_state,
            health_interval.map(|interval| (now, interval)),
            interfaces,
            local_reflexive_ips,
        );
        if let Some(member) = &conn_state.member_paths
            && let Some(health) = &member.policy.direct_health
        {
            let healthy = context.paths().any(|path| {
                    !path.is_suspect()
                        && (path.network_path().is_ip()
                            || matches!(path.network_path(), transports::FourTuple::Custom { remote, .. }
                                if member.policy.acked_custom_transports.is_direct(remote.id())))
                        && path.stats().is_some_and(|stats| stats.acknowledgment.is_some())
                });
            health.send_if_modified(|previous| {
                let changed = *previous != healthy;
                *previous = healthy;
                changed
            });
        }
        let fused = self.is_member();
        let mut stream_paths = Vec::new();
        let selected_for_conn = if matches!(self, Self::Control { .. })
            && let Some(exact) = conn_state.retained_control_custom.as_ref()
        {
            // Confirmation must traverse the newly qualified exact route,
            // even when the signaling path has a lower measured latency.
            conn_state.paths.iter().find_map(|(id, path)| (matches!(&path.address, transports::FourTuple::Custom { remote, .. } if remote == exact) && conn_state.may_select(path)).then_some(*id))
        } else if let Some(selector) = selector {
            let decision = selector.select(&context);
            let selected = decision.for_connection(conn_state, &conn).or(current);
            stream_paths = decision.stream_paths;
            selected
        } else if matches!(self, Self::Ordinary)
            && let Some(selected) = peer_selected.and_then(|selected| {
                conn_state.paths.iter().find_map(|(id, path)| {
                    (selected == path && conn_state.path_is_qualified(*id, &conn)).then_some(*id)
                })
            })
        {
            // Apply the peer decision without invoking the legacy callback
            // again. A hint never transfers another connection's capability.
            Some(selected)
        } else {
            // Restricted paths, or a peer preference that this connection
            // cannot own, use the same built-in scorer on qualified paths.
            let decision =
                crate::socket::biased_rtt_path_selector::BiasedRttPathSelector::default()
                    .select(&context);
            let selected = decision.for_connection(conn_state, &conn).or(current);
            stream_paths = decision.stream_paths;
            selected
        };

        let selected_binding = selected_for_conn.and_then(|id| conn_state.paths.get(&id));
        let standby_on_direct = conn_state.member_paths.as_ref().is_some_and(|member| {
            !member.policy.business_active()
                && selected_binding.is_some_and(|binding| binding.is_ip())
                && selected_for_conn.is_some_and(|id| {
                    !conn_state.suspect_paths.contains_key(&id)
                        && conn.path_stats(id).is_some_and(|stats| {
                            member.has_current_ack(id, &stats) && context.has_fresh_ack(&stats)
                        })
                })
        });
        let standby_recycle_direct_custom =
            conn_state.member_paths.as_ref().is_some_and(|member| {
                !member.policy.business_active()
                    && !member.policy.has_concurrent_business().unwrap_or(false)
                    && member.standby_recycle_ready(now)
                    && selected_binding.is_some_and(|binding| binding.is_ip())
                    && selected_for_conn.is_some_and(|id| {
                        !conn_state.suspect_paths.contains_key(&id)
                            && conn
                                .path_stats(id)
                                .is_some_and(|stats| member.has_current_ack(id, &stats))
                    })
            });
        let return_business_to_relay = conn_state.member_paths.as_ref().is_some_and(|member| {
            selected_binding.is_some_and(|binding| {
                binding.is_relay() || member.policy.is_member_relay_custom(binding)
            })
        });
        if fused {
            let mut seen_bindings = Vec::new();
            let mut business_paths = Vec::new();
            // Prefer the current binding's exact path ID if more than one
            // QUIC path names that same binding.
            if let Some(id) = selected_for_conn
                && stream_paths.contains(&(conn_state.connection_id, id))
            {
                seen_bindings.extend(conn_state.paths.get(&id));
                business_paths.push(id);
            }
            for (owner, id) in stream_paths {
                if owner == conn_state.connection_id
                    && conn_state.path_is_qualified(id, &conn)
                    && let Some(binding) = conn_state.paths.get(&id)
                    && !seen_bindings.contains(&binding)
                {
                    seen_bindings.push(binding);
                    business_paths.push(id);
                }
            }
            let (origin, new_split) = if let Some(member) = &conn_state.member_paths
                && let Some(concurrent) = member.policy.has_concurrent_business()
            {
                let ready = conn_state
                    .direct_path_health(conn, member, interfaces, local_reflexive_ips)
                    .ready;
                let member = conn_state
                    .member_paths
                    .as_mut()
                    .expect("checked member paths");
                let sending_direct = selected_for_conn.is_some_and(|id| ready.contains(&id));
                if !sending_direct {
                    // Comparable direct backups must not carry business while
                    // the current policy selects a healthy relay.
                    business_paths.clear();
                }
                let split = member.direct_split.update(
                    selected_for_conn,
                    &business_paths,
                    sending_direct,
                    concurrent,
                    (now, health_interval.expect("member reevaluation interval")),
                    conn,
                );
                let origin = split
                    .map(|(original, _)| original)
                    .or_else(|| {
                        member
                            .direct_split
                            .pending
                            .as_ref()
                            .map(|pending| pending.original)
                    })
                    .or(selected_for_conn);
                (origin, split)
            } else {
                (None, None)
            };
            conn.set_member_business_paths(selected_for_conn, &business_paths, origin, new_split);
        }

        if let Some(repair) = conn_state
            .member_paths
            .as_ref()
            .and_then(|member| member.policy.repair.as_ref())
        {
            let failed =
                selected_for_conn.is_none_or(|id| conn_state.suspect_paths.contains_key(&id));
            repair.send_if_modified(|current| {
                if *current == failed {
                    return false;
                }
                *current = failed;
                true
            });
        }

        Some(RoutingDecision {
            selected: selected_for_conn,
            current_id,
            current,
            mode: self,
            standby_on_direct,
            standby_recycle_direct_custom,
            health_interval,
            return_business_to_relay,
        })
    }
}

impl RoutingDecision {
    pub(super) fn should_recycle_direct_custom(
        &self,
        state: &ConnectionState,
        binding: &transports::PathBinding,
    ) -> bool {
        self.standby_recycle_direct_custom
            && state
                .member_paths
                .as_ref()
                .is_some_and(|member| member.policy.is_direct_custom(binding))
    }

    pub(super) fn is_selected(
        &self,
        state: &ConnectionState,
        id: PathId,
        binding: &transports::PathBinding,
    ) -> bool {
        if self.mode.is_member() {
            self.selected == Some(id)
        } else {
            self.selected.and_then(|id| state.paths.get(&id)) == Some(binding)
        }
    }

    pub(super) fn handoff(&self, state: &ConnectionState) -> Option<PathId> {
        state
            .pending_stream_handoff
            .or(self.current_id.filter(|id| {
                if self.mode.is_member() {
                    Some(*id) != self.selected
                        && (self.current.is_none() || state.suspect_paths.contains_key(id))
                } else {
                    state.suspect_paths.contains_key(id)
                        && self.current.is_some()
                        && state.paths.get(id) != self.selected.and_then(|id| state.paths.get(&id))
                }
            }))
    }

    pub(super) fn keep_path(
        &self,
        state: &ConnectionState,
        conn: &noq::Connection,
        id: PathId,
        binding: &transports::PathBinding,
        stats: &PathStats,
        now: Instant,
    ) -> bool {
        state.member_paths.as_ref().is_some_and(|member| {
            conn.business_on_path(id)
                || member
                    .new_path_probes
                    .get(&id)
                    .is_some_and(|(deadline, _)| now < *deadline)
                || (!self.standby_on_direct
                    && !(self.standby_recycle_direct_custom
                        && member.policy.is_direct_custom(binding))
                    && self.selected.and_then(|id| state.paths.get(&id)) != Some(binding)
                    && !state.suspect_paths.contains_key(&id)
                    && self
                        .health_interval
                        .is_some_and(|interval| has_fresh_ack(stats, now, interval)))
        })
    }

    fn retain_suspect_on_activated(
        &self,
        suspect_paths: &mut FxHashMap<PathId, SuspectPath>,
        handoff: Option<PathId>,
        mut requeue: impl FnMut(PathId) -> bool,
    ) {
        let selected_for_conn = self.selected;
        if let Some(id) = handoff.filter(|id| Some(*id) != selected_for_conn)
            && requeue(id)
            && let Some(suspect) = suspect_paths.get_mut(&id)
        {
            // PTO probes the old carrier. Once a replacement is Available,
            // let ordinary scheduling send the old path's outstanding data.
            suspect.retained_for_recovery = true;
        }
        for (&id, suspect) in suspect_paths.iter_mut() {
            if Some(id) != selected_for_conn && requeue(id) {
                // A previously selected path can become suspect after the
                // switch, leaving in-flight frames there even when an
                // unsplit stream has no explicit path assignment. Split
                // streams can also lose a backup without a selection change.
                // Never retain an unselected secondary path for recovery: it
                // must remain eligible for `close_secondary_ip` once the 6s
                // upgrade protection expires.
                if self.current_id == Some(id) {
                    suspect.retained_for_recovery = true;
                }
            }
        }
    }

    pub(super) fn finish(
        self,
        state: &mut ConnectionState,
        conn: &noq::Connection,
        conn_id: ConnId,
        activated: bool,
        handoff: Option<PathId>,
        now: Instant,
    ) {
        let selected_for_conn = self.selected;
        if activated {
            state.pending_stream_handoff = None;
            self.retain_suspect_on_activated(&mut state.suspect_paths, handoff, |id| {
                if let Some(path) = conn.path(id) {
                    path.requeue_unacknowledged_stream_frames();
                    true
                } else {
                    false
                }
            });
            if self.return_business_to_relay {
                conn.return_business_to_preferred_path();
            }
        } else if self.mode.is_member() {
            // Selection can become empty while the replacement is being
            // qualified. Preserve the old carrier across that gap.
            state.pending_stream_handoff = handoff;
        }

        if let Some(member) = &mut state.member_paths {
            member.new_path_probes.retain(|id, (deadline, probe)| {
                now < *deadline
                    && !(activated && selected_for_conn == Some(*id))
                    && probe.is_acknowledged().is_ok()
            });
        }

        // Record the new selected path in the path watcher.
        if self.mode.is_member() || selected_for_conn.is_some() {
            if self.mode.is_member()
                && self.current_id != selected_for_conn
                && std::env::var_os("MIOCUBE_TRACE_PEER_IPV6").is_some()
            {
                eprintln!(
                    "PEER_IPV6 member-selected stable_id={} before={:?} after={selected_for_conn:?} binding={:?}",
                    conn_id.0,
                    self.current_id,
                    self.selected.and_then(|id| state.paths.get(&id)),
                );
            }
            state.path_state.record_selected(selected_for_conn);
        }
    }
}

#[cfg(test)]
mod observation_tests {
    use super::*;

    #[test]
    fn qualified_round_distinguishes_bindings_to_the_same_peer() {
        use netwatch::{
            AddressScope::{Overlay, PrivateLan},
            interfaces::{Interface, InterfaceKind, InterfaceSpec, IpNet, Ipv4Net, State},
        };

        let ethernet = std::net::Ipv4Addr::new(10, 1, 1, 2);
        let tunnel = std::net::Ipv4Addr::new(10, 8, 0, 1);
        let interfaces = State::from_interfaces(
            [
                ("eth0", InterfaceKind::Regular, ethernet, 24),
                ("wg0", InterfaceKind::Tunnel, tunnel, 8),
            ]
            .into_iter()
            .map(|(name, kind, ip, prefix)| {
                Interface::from_spec(InterfaceSpec {
                    name: name.into(),
                    kind,
                    is_up: true,
                    addrs: vec![IpNet::V4(Ipv4Net::new(ip, prefix).unwrap())],
                    ..Default::default()
                })
            })
            .collect(),
            None,
        );
        let bindings = [Some(ethernet.into()), Some(tunnel.into()), None].map(|local| {
            transports::FourTuple::Ip {
                local,
                remote: "10.1.1.3:4433".parse().unwrap(),
            }
        });
        let paths = bindings
            .iter()
            .map(|binding| PathSelectionData::for_test(binding, Some(PathStats::default())))
            .collect();
        let mut context = PathSelectionContext::for_test(None, paths);
        context.interfaces = Some(&interfaces);
        let round = context.qualified_round(|_| None).unwrap();
        assert_eq!(
            round.observations().map(|p| p.scope).collect::<Vec<_>>(),
            [Some(PrivateLan), Some(Overlay), Some(Overlay)]
        );
    }

    #[test]
    fn peer_backup_survives_a_round_with_a_suspect_alternative() {
        let [primary, spare] = ["8.8.8.8:9", "1.1.1.1:9"].map(|addr| transports::FourTuple::Ip {
            local: None,
            remote: addr.parse().unwrap(),
        });
        let mut current = PathSelectionData::for_test(&primary, Some(PathStats::default()));
        current.remote_status = Some((PathStatus::Backup, 2));
        let mut stats = PathStats::default();
        stats.udp_tx.datagrams = 500;
        stats.lost_packets = 50;
        stats.congestion_events = 5;
        let mut other = PathSelectionData::for_test(&spare, Some(stats));
        other.remote_status = Some((PathStatus::Available, 3));
        // Live qualification can omit a suspect spare altogether.
        for suspect in [None, Some(true), Some(false)] {
            let mut paths = vec![current.clone()];
            if let Some(suspect) = suspect {
                other.suspect = suspect;
                paths.push(other.clone());
            }
            let context = PathSelectionContext::for_test(Some(&primary), paths);
            let round = context.qualified_round(|_| None).unwrap();
            let mut observations = round.observations();
            let vetoed = observations.next().unwrap();
            assert!(vetoed.current);
            assert_eq!(vetoed.peer_available, Some((false, 2)));
            let Some(suspect) = suspect else {
                assert!(observations.next().is_none());
                continue;
            };
            let alternate = observations.next().unwrap();
            assert!(!alternate.current);
            assert_eq!(alternate.path_id, 1);
            assert_eq!(alternate.suspect, suspect);
            assert_eq!(alternate.peer_available, Some((true, 3)));
            assert_eq!(alternate.sample.tx_datagrams, 500);
            assert_eq!(alternate.sample.lost_packets, 50);
            assert_eq!(alternate.sample.effective_congestion_events, 5);
        }
    }

    #[test]
    fn qualified_indices_are_local_to_one_invocation_even_with_identical_paths() {
        let bindings =
            ["192.168.1.5:9", "8.8.8.8:9", "100.64.1.5:9"].map(|addr| transports::FourTuple::Ip {
                local: None,
                remote: addr.parse().unwrap(),
            });
        let paths = bindings
            .iter()
            .enumerate()
            .map(|(index, path)| {
                let mut stats = PathStats::default();
                stats.udp_tx.datagrams = index as u64 * 200;
                stats.congestion_events = index as u64 * 3;
                stats.spurious_congestion_events = index as u64 * 2;
                let mut data = PathSelectionData::for_test(path, Some(stats));
                data.remote_status = match index {
                    0 => Some((PathStatus::Available, 10)),
                    1 => Some((PathStatus::Backup, 11)),
                    _ => None,
                };
                data
            })
            .collect();
        let context = PathSelectionContext::for_test(None, paths);
        let round = context.qualified_round(|_| None).unwrap();
        let observations = round.observations().collect::<Vec<_>>();
        assert_eq!(observations[0].peer_available, Some((true, 10)));
        assert_eq!(observations[1].peer_available, Some((false, 11)));
        assert_eq!(observations[2].peer_available, None);
        assert_eq!(observations[0].sample.measured_lost_packets, None);
        assert_eq!(observations[1].sample.measured_lost_packets, Some(0));
        assert_eq!(observations[1].sample.measured_rtt, None);
        assert_eq!(observations[1].sample.effective_congestion_events, 1);
        assert_eq!(observations[1].sample.raw_congestion_events, 3);
        assert_eq!(
            round.observations().map(|p| p.scope).collect::<Vec<_>>(),
            [
                Some(netwatch::AddressScope::PrivateLan),
                Some(netwatch::AddressScope::Public),
                Some(netwatch::AddressScope::Overlay),
            ]
        );
        let chosen = round.resolve(round.identity(), Some(1), &[1]);
        assert_eq!(chosen.selected().unwrap().address, bindings[1]);
        let mut next = context.qualified_round(|_| None).unwrap();
        for generation in [(0, 0), (0, 1), (1, 0)] {
            next.identity = generation;
            let stale = next.resolve(round.identity(), Some(1), &[0, 1]);
            assert!(stale.selected().is_none());
            assert!(stale.stream_paths.is_empty());
        }
        let invalid = round.resolve(round.identity(), Some(0), &[3]);
        assert!(invalid.selected().is_none());
    }
}

#[cfg(test)]
mod direct_split_tests {
    use super::*;

    #[test]
    fn triggers_from_zero_to_two_expands_top_k_and_shrinks_on_degradation() {
        let mut split = DirectSplit::default();
        let t0 = Instant::now();
        let interval = Duration::from_millis(500);
        let p0 = PathId::from(0u32);
        let p1 = PathId::from(1u32);
        let p2 = PathId::from(2u32);

        // 0 -> 2 direct paths appear simultaneously (never went through len == 1):
        // must immediately start pending split (p0 -> p1).
        let occupied_p0 = |id: PathId| id == p0;
        let fresh_ack = |_id: PathId, _since: Instant| true;
        assert_eq!(
            split.update_with(
                Some(p0),
                &[p0, p1],
                true,
                true,
                (t0, interval),
                occupied_p0,
                fresh_ack
            ),
            None
        );
        assert_eq!(
            split.update_with(
                Some(p0),
                &[p0, p1],
                true,
                true,
                (t0 + Duration::from_millis(400), interval),
                occupied_p0,
                fresh_ack,
            ),
            None
        );
        assert_eq!(
            split.update_with(
                Some(p0),
                &[p0, p1],
                true,
                true,
                (t0 + interval, interval),
                occupied_p0,
                fresh_ack,
            ),
            Some((p0, p1))
        );

        // 2 -> 3 paths (p0 and p1 now occupied, p2 joins Top-K): picks idle p2 as next spare.
        let occupied_p0_p1 = |id: PathId| id == p0 || id == p1;
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(
            split.update_with(
                Some(p0),
                &[p0, p1, p2],
                true,
                true,
                (t1, interval),
                occupied_p0_p1,
                fresh_ack,
            ),
            None
        );
        // p2 degrades and leaves comparable before interval finishes -> pending resets.
        assert_eq!(
            split.update_with(
                Some(p0),
                &[p0, p1],
                true,
                true,
                (t1 + Duration::from_millis(200), interval),
                occupied_p0_p1,
                fresh_ack,
            ),
            None
        );
        assert!(split.pending.is_none());

        // When p2 returns later, it starts a fresh interval and splits once confirmed.
        let t2 = t1 + Duration::from_secs(1);
        assert_eq!(
            split.update_with(
                Some(p0),
                &[p0, p1, p2],
                true,
                true,
                (t2, interval),
                occupied_p0_p1,
                fresh_ack,
            ),
            None
        );
        assert_eq!(
            split.update_with(
                Some(p0),
                &[p0, p1, p2],
                true,
                true,
                (t2 + interval, interval),
                occupied_p0_p1,
                fresh_ack,
            ),
            Some((p0, p2))
        );
    }
}

#[cfg(test)]
mod secondary_recovery_tests {
    use super::*;

    fn test_decision(selected: Option<PathId>, current_id: Option<PathId>) -> RoutingDecision {
        RoutingDecision {
            selected,
            current_id,
            current: current_id,
            mode: ConnectionRouting::Member,
            standby_on_direct: true,
            standby_recycle_direct_custom: false,
            health_interval: Some(MEMBER_REEVALUATION_INTERVAL),
            return_business_to_relay: false,
        }
    }

    #[test]
    fn unselected_suspect_secondary_ip_is_not_retained_and_closes_at_six_seconds() {
        let primary = PathId::from(0u32);
        let secondary_v6 = PathId::from(1u32);
        let demoted_handoff = PathId::from(2u32);
        let demoted_current = PathId::from(3u32);

        let t0 = Instant::now();
        let budget = new_path_probe_budget(
            true,
            MEMBER_REEVALUATION_INTERVAL,
            Duration::from_millis(100),
        );
        assert_eq!(budget, NEW_IP_PATH_UPGRADE_PROTECTION);
        let deadline = t0 + budget;

        let mut suspect_paths = FxHashMap::default();
        suspect_paths.insert(secondary_v6, SuspectPath::new(t0 + Duration::from_secs(1)));

        // 1. Primary stays selected while never-selected secondary IPv6 becomes suspect:
        //    unacked stream frames are still requeued, but `retained_for_recovery` stays false.
        let mut requeued = Vec::new();
        test_decision(Some(primary), Some(primary)).retain_suspect_on_activated(
            &mut suspect_paths,
            None,
            |id| {
                requeued.push(id);
                true
            },
        );
        assert!(requeued.contains(&secondary_v6));
        assert!(
            !suspect_paths[&secondary_v6].retained_for_recovery,
            "never-selected suspect secondary IP must not be retained for recovery"
        );

        // 2. Both explicit `handoff` and `self.current_id` still set `retained_for_recovery = true`,
        //    while `secondary_v6` still remains `retained_for_recovery = false`.
        suspect_paths.insert(
            demoted_handoff,
            SuspectPath::new(t0 + Duration::from_secs(2)),
        );
        suspect_paths.insert(
            demoted_current,
            SuspectPath::new(t0 + Duration::from_secs(2)),
        );
        test_decision(Some(primary), Some(demoted_current)).retain_suspect_on_activated(
            &mut suspect_paths,
            Some(demoted_handoff),
            |_| true,
        );
        assert!(suspect_paths[&demoted_handoff].retained_for_recovery);
        assert!(suspect_paths[&demoted_current].retained_for_recovery);
        assert!(!suspect_paths[&secondary_v6].retained_for_recovery);

        // 3. Secondary IPv6 is protected during the 6s upgrade window and closes on time at 6s.
        let secondary_v6_binding = transports::PathBinding::from_remote(transports::Addr::Ip(
            "[2001:db8::2]:4433".parse().unwrap(),
        ));
        let before_deadline = t0 + Duration::from_millis(5_999);
        let keep_before = before_deadline < deadline;
        assert!(keep_before);
        assert_eq!(
            miocube_ext::should_close_direct_path(
                true,
                &secondary_v6_binding,
                2,
                1,
                false,
                keep_before,
                false,
                false,
                suspect_paths.get(&secondary_v6),
                true,
                false,
            ),
            (false, true),
            "secondary IP stays protected before 6s"
        );

        let at_deadline = t0 + Duration::from_secs(6);
        let keep_at_six_secs = at_deadline < deadline;
        assert!(!keep_at_six_secs);
        assert_eq!(
            miocube_ext::should_close_direct_path(
                true,
                &secondary_v6_binding,
                2,
                1,
                false,
                keep_at_six_secs,
                false,
                false,
                suspect_paths.get(&secondary_v6),
                true,
                false,
            ),
            (true, true),
            "unselected suspect secondary IP must close via close_secondary_ip at 6s"
        );

        // 4. Demoted primary retained for recovery is NOT closed even after 6s.
        assert_eq!(
            miocube_ext::should_close_direct_path(
                true,
                &secondary_v6_binding,
                2,
                1,
                false,
                false,
                false,
                false,
                suspect_paths.get(&demoted_current),
                true,
                false,
            ),
            (false, true),
            "retained_for_recovery path must remain open"
        );
    }
}
